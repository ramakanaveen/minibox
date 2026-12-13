//! Shared storage layout (DATA_DIR, visible to the API and every worker):
//!
//! ```text
//! files/<sha256>.parquet        uploads, content-addressed (same file = same id)
//! tmp/                          uploads in progress
//! jobs/<id>/spec.json           the validated job
//! jobs/<id>/job/<code file>     the submitted code
//! jobs/<id>/out/                /work copied out of the sandbox
//! jobs/<id>/report.json         the sandbox report (status, stdout, stderr, layers)
//! ```

use crate::model::{valid_file_id, valid_job_id, JobSpec};
use anyhow::{Context, Result};
use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const PARQUET_MAGIC: &[u8] = b"PAR1";

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

#[derive(Debug, PartialEq)]
pub enum UploadError {
    TooLarge,
    NotParquet,
    Io(String),
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root }
    }

    pub async fn init(&self) -> Result<()> {
        for d in ["files", "tmp", "jobs"] {
            tokio::fs::create_dir_all(self.root.join(d)).await.with_context(|| format!("creating {}/{d}", self.root.display()))?;
        }
        Ok(())
    }

    pub fn file_path(&self, file_id: &str) -> Option<PathBuf> {
        valid_file_id(file_id).then(|| self.root.join("files").join(format!("{file_id}.parquet")))
    }

    pub fn file_exists(&self, file_id: &str) -> bool {
        self.file_path(file_id).is_some_and(|p| p.is_file())
    }

    pub fn job_dir(&self, id: &str) -> Option<PathBuf> {
        valid_job_id(id).then(|| self.root.join("jobs").join(id))
    }

    /// Stream an upload to disk, hashing as we go. Returns (file_id, size).
    pub async fn save_upload<S, E>(&self, mut body: S, max: u64) -> Result<(String, u64), UploadError>
    where
        S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let io = |e: std::io::Error| UploadError::Io(e.to_string());
        let tmp = self.root.join("tmp").join(uuid::Uuid::new_v4().to_string());
        let mut f = tokio::fs::File::create(&tmp).await.map_err(io)?;
        let mut hasher = Sha256::new();
        let (mut size, mut head, mut tail) = (0u64, Vec::<u8>::with_capacity(4), Vec::<u8>::with_capacity(8));
        let result = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|e| UploadError::Io(e.to_string()))?;
                size += chunk.len() as u64;
                if size > max {
                    return Err(UploadError::TooLarge);
                }
                if head.len() < 4 {
                    head.extend(chunk.iter().take(4 - head.len()));
                }
                tail.extend_from_slice(&chunk[chunk.len().saturating_sub(4)..]);
                let excess = tail.len().saturating_sub(4);
                tail.drain(..excess);
                hasher.update(&chunk);
                f.write_all(&chunk).await.map_err(io)?;
            }
            if size < 12 || head != PARQUET_MAGIC || tail != PARQUET_MAGIC {
                return Err(UploadError::NotParquet);
            }
            f.sync_all().await.map_err(io)?;
            Ok(())
        }
        .await;
        drop(f);
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        let id = hex::encode(hasher.finalize());
        let dest = self.file_path(&id).expect("sha256 hex is a valid id");
        if dest.exists() {
            let _ = tokio::fs::remove_file(&tmp).await; // already have it
        } else {
            tokio::fs::rename(&tmp, &dest).await.map_err(io)?;
        }
        Ok((id, size))
    }

    /// Write spec.json and the code file for a new job.
    pub async fn create_job(&self, spec: &JobSpec, code: &str) -> Result<()> {
        let dir = self.job_dir(&spec.id).context("bad job id")?;
        tokio::fs::create_dir_all(dir.join("job")).await?;
        tokio::fs::write(dir.join("job").join(spec.kind.code_file()), code).await?;
        tokio::fs::write(dir.join("spec.json"), serde_json::to_vec_pretty(spec)?).await?;
        Ok(())
    }

    pub async fn load_spec(&self, id: &str) -> Result<JobSpec> {
        let dir = self.job_dir(id).context("bad job id")?;
        let raw = tokio::fs::read(dir.join("spec.json")).await.with_context(|| format!("reading spec of job {id}"))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Path of an output file, if `rel` is a plain relative path inside out/.
    pub fn output_path(&self, id: &str, rel: &str) -> Option<PathBuf> {
        let ok = !rel.is_empty()
            && rel.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.chars().any(|ch| ch.is_control()));
        if !ok {
            return None;
        }
        Some(self.job_dir(id)?.join("out").join(rel))
    }

    /// Delete job directories and stale temp uploads older than `ttl`.
    pub async fn sweep(&self, ttl: std::time::Duration) -> usize {
        let mut removed = 0;
        for sub in ["jobs", "tmp"] {
            let Ok(mut rd) = tokio::fs::read_dir(self.root.join(sub)).await else { continue };
            while let Ok(Some(e)) = rd.next_entry().await {
                let old = e.metadata().await.ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age > ttl);
                if old {
                    let p = e.path();
                    let r = if p.is_dir() { tokio::fs::remove_dir_all(&p).await } else { tokio::fs::remove_file(&p).await };
                    removed += r.is_ok() as usize;
                }
            }
        }
        removed
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("boxd-store-{}", uuid::Uuid::new_v4()));
        (Store::new(dir.clone()), dir)
    }

    fn stream(chunks: Vec<&'static [u8]>) -> impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin {
        futures_util::stream::iter(chunks.into_iter().map(|c| Ok(bytes::Bytes::from_static(c))))
    }

    #[tokio::test]
    async fn uploads_are_content_addressed_and_checked() {
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        let (id, size) = s.save_upload(stream(vec![b"PAR1", b"some-bytes", b"PA", b"R1"]), 1024).await.unwrap();
        assert_eq!(size, 18);
        assert!(s.file_exists(&id));
        let (id2, _) = s.save_upload(stream(vec![b"PAR1some-bytesPAR1"]), 1024).await.unwrap();
        assert_eq!(id, id2, "same bytes, same id");
        assert_eq!(s.save_upload(stream(vec![b"hello world, not parquet"]), 1024).await, Err(UploadError::NotParquet));
        assert_eq!(s.save_upload(stream(vec![b"PAR1", &[0u8; 100], b"PAR1"]), 50).await, Err(UploadError::TooLarge));
        assert_eq!(std::fs::read_dir(dir.join("tmp")).unwrap().count(), 0, "failed uploads leave nothing behind");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn output_paths_stay_inside() {
        let (s, _) = tmp_store();
        let id = uuid::Uuid::new_v4().to_string();
        assert!(s.output_path(&id, "result.json").is_some());
        assert!(s.output_path(&id, "a/b.csv").is_some());
        for bad in ["", "../spec.json", "a/../../x", "/etc/passwd", "a//b"] {
            assert!(s.output_path(&id, bad).is_none(), "{bad}");
        }
        assert!(s.output_path("not-a-uuid", "x").is_none());
    }
}
