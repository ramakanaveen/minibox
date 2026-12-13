//! Shared storage layout (DATA_DIR, visible to the API and every worker):
//!
//! ```text
//! files/<sha256>.parquet        uploads, content-addressed (same file = same id);
//! files/<sha256>.data           Parquet files (checked) as .parquet, anything else
//!                               (CSV, JSON, ...; only via /v2/files) as .data, so the
//!                               same bytes always land at the same path;
//!                               mtime = last use, so unused uploads can expire
//! pins/<sha256>/<job id>        a job that was accepted with this upload and hasn't
//!                               finished: the upload is never deleted while pinned
//! locks/<xx>.lock               flock()s that serialise publishing, pinning and
//!                               deleting uploads (striped by the id's first byte)
//! tmp/                          uploads in progress
//! jobs/<id>/spec.json           the validated job
//! jobs/<id>/status.json         its status (written by the queue, see queue.rs)
//! jobs/<id>/job/<code file>     the submitted code
//! jobs/<id>/runs/<attempt>/     one directory per attempt; the status's `run`
//!     report.json, out/         field names the one whose results count
//! queue/                        the job queue (see queue.rs)
//! ```
//!
//! The locks are advisory `flock`s on files in DATA_DIR plus an in-process
//! mutex (see fslock.rs), so they work across threads, processes and hosts.
//! When DATA_DIR is a network filesystem shared by several hosts, it must
//! support `flock` (NFSv4 and most cloud file services do).

use crate::model::{valid_file_id, valid_job_id, JobSpec};

/// An attempt token: 32 lowercase hex characters (a simple UUID).
pub fn valid_run(r: &str) -> bool {
    r.len() == 32
        && r.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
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
        for d in ["files", "tmp", "jobs", "pins", "locks"] {
            tokio::fs::create_dir_all(self.root.join(d))
                .await
                .with_context(|| format!("creating {}/{d}", self.root.display()))?;
        }
        Ok(())
    }

    /// The stored object of upload `file_id` (`.data` if there is one, else `.parquet`).
    fn object(root: &Path, file_id: &str) -> PathBuf {
        let data = root.join("files").join(format!("{file_id}.data"));
        if data.is_file() {
            data
        } else {
            root.join("files").join(format!("{file_id}.parquet"))
        }
    }

    pub fn file_path(&self, file_id: &str) -> Option<PathBuf> {
        valid_file_id(file_id).then(|| Self::object(&self.root, file_id))
    }

    /// Any upload (v2 jobs).
    pub fn file_exists(&self, file_id: &str) -> bool {
        self.file_path(file_id).is_some_and(|p| p.is_file())
    }

    /// A Parquet upload (the only kind v1 jobs read).
    pub fn parquet_exists(&self, file_id: &str) -> bool {
        valid_file_id(file_id)
            && self
                .root
                .join("files")
                .join(format!("{file_id}.parquet"))
                .is_file()
    }

    pub fn job_dir(&self, id: &str) -> Option<PathBuf> {
        valid_job_id(id).then(|| self.root.join("jobs").join(id))
    }

    /// Where an attempt's report and outputs live. `None` is the layout of jobs
    /// from before per-attempt directories (report.json and out/ in the job dir).
    pub fn run_dir(&self, id: &str, run: Option<&str>) -> Option<PathBuf> {
        let dir = self.job_dir(id)?;
        match run {
            None => Some(dir),
            Some(r) if valid_run(r) => Some(dir.join("runs").join(r)),
            Some(_) => None,
        }
    }

    /// Run `f` holding the lock that covers upload `file_id` (blocking).
    fn with_file_lock<T>(
        root: &Path,
        file_id: &str,
        f: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        crate::fslock::locked(
            &root.join("locks").join(format!("{}.lock", &file_id[..2])),
            f,
        )
    }

    /// Pin the uploads a job reads, so they can't expire before the job
    /// finishes, and mark them used. Ok(Err(id)) if an upload doesn't exist
    /// (any pins already taken are released).
    pub async fn pin_inputs(
        &self,
        job_id: &str,
        file_ids: &[String],
    ) -> Result<Result<(), String>> {
        anyhow::ensure!(valid_job_id(job_id), "bad job id");
        let root = self.root.clone();
        let (job, ids) = (job_id.to_string(), file_ids.to_vec());
        let missing = tokio::task::spawn_blocking(move || -> std::io::Result<Option<String>> {
            for (i, id) in ids.iter().enumerate() {
                if !valid_file_id(id) {
                    return Ok(Some(id.clone()));
                }
                let found = Self::with_file_lock(&root, id, || {
                    let file = Self::object(&root, id);
                    if !file.is_file() {
                        return Ok(false);
                    }
                    let pins = root.join("pins").join(id);
                    std::fs::create_dir_all(&pins)?;
                    std::fs::write(pins.join(&job), b"")?;
                    std::fs::File::open(&file)?.set_modified(std::time::SystemTime::now())?;
                    Ok(true)
                })?;
                if !found {
                    for done in &ids[..i] {
                        let _ = std::fs::remove_file(root.join("pins").join(done).join(&job));
                    }
                    return Ok(Some(id.clone()));
                }
            }
            Ok(None)
        })
        .await??;
        Ok(missing.map_or(Ok(()), Err))
    }

    /// Release a finished (or refused) job's pins.
    pub async fn unpin_inputs(&self, job_id: &str, file_ids: &[String]) {
        for id in file_ids.iter().filter(|id| valid_file_id(id)) {
            let _ = tokio::fs::remove_file(self.root.join("pins").join(id).join(job_id)).await;
        }
    }

    /// Mark a job directory as just used (results are kept JOB_TTL_S from completion).
    pub async fn touch_job(&self, id: &str) {
        if let Some(dir) = self.job_dir(id) {
            let _ = tokio::task::spawn_blocking(move || {
                std::fs::File::open(dir).and_then(|f| f.set_modified(std::time::SystemTime::now()))
            })
            .await;
        }
    }

    /// Delete a job that was never accepted.
    pub async fn remove_job(&self, id: &str) {
        if let Some(dir) = self.job_dir(id) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }

    /// Stream a Parquet upload (v1) to disk, hashing as we go. Returns (file_id, size).
    pub async fn save_upload<S, E>(&self, body: S, max: u64) -> Result<(String, u64), UploadError>
    where
        S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        self.save(body, max, true)
            .await
            .map(|(id, size, _)| (id, size))
    }

    /// Stream any upload (v2: Parquet, CSV, JSON, ...). Returns (file_id, size, is_parquet).
    pub async fn save_upload_any<S, E>(
        &self,
        body: S,
        max: u64,
    ) -> Result<(String, u64, bool), UploadError>
    where
        S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        self.save(body, max, false).await
    }

    async fn save<S, E>(
        &self,
        mut body: S,
        max: u64,
        require_parquet: bool,
    ) -> Result<(String, u64, bool), UploadError>
    where
        S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let io = |e: std::io::Error| UploadError::Io(e.to_string());
        let tmp = self.root.join("tmp").join(uuid::Uuid::new_v4().to_string());
        let mut f = tokio::fs::File::create(&tmp).await.map_err(io)?;
        let mut hasher = Sha256::new();
        let (mut size, mut head, mut tail) = (
            0u64,
            Vec::<u8>::with_capacity(4),
            Vec::<u8>::with_capacity(8),
        );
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
            let parquet = size >= 12 && head == PARQUET_MAGIC && tail == PARQUET_MAGIC;
            if require_parquet && !parquet {
                return Err(UploadError::NotParquet);
            }
            f.sync_all().await.map_err(io)?;
            Ok(parquet)
        }
        .await;
        drop(f);
        let parquet = match result {
            Ok(p) => p,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        let id = hex::encode(hasher.finalize());
        // The content decides the path: the same bytes always get the same object.
        let dest = self
            .root
            .join("files")
            .join(format!("{id}.{}", if parquet { "parquet" } else { "data" }));
        // Publish under the file's lock, so a concurrent sweep can't delete the
        // upload between "it's already there" and "mark it used".
        let (root, fid) = (self.root.clone(), id.clone());
        let published = tokio::task::spawn_blocking(move || {
            Self::with_file_lock(&root, &fid, || {
                if dest.is_file() {
                    std::fs::File::open(&dest)?.set_modified(std::time::SystemTime::now())?;
                    std::fs::remove_file(&tmp) // already have it
                } else {
                    std::fs::rename(&tmp, &dest)
                }
            })
        })
        .await
        .map_err(|e| UploadError::Io(e.to_string()))?;
        published.map_err(io)?;
        Ok((id, size, parquet))
    }

    /// Mark an upload as just used (sets its mtime to now), so it doesn't
    /// expire while people are still running jobs on it. Returns false if
    /// the file doesn't exist.
    pub async fn touch_file(&self, file_id: &str) -> bool {
        let Some(p) = self.file_path(file_id) else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            std::fs::File::open(p)
                .and_then(|f| f.set_modified(std::time::SystemTime::now()))
                .is_ok()
        })
        .await
        .unwrap_or(false)
    }

    /// Write spec.json and the job files (code, parameters) for a new job.
    pub async fn create_job(&self, spec: &JobSpec, files: &[(&str, &[u8])]) -> Result<()> {
        let dir = self.job_dir(&spec.id).context("bad job id")?;
        tokio::fs::create_dir_all(dir.join("job")).await?;
        for (name, data) in files {
            anyhow::ensure!(minibox::valid_name(name), "bad job file name {name:?}");
            tokio::fs::write(dir.join("job").join(name), data).await?;
        }
        tokio::fs::write(dir.join("spec.json"), serde_json::to_vec_pretty(spec)?).await?;
        Ok(())
    }

    pub async fn load_spec(&self, id: &str) -> Result<JobSpec> {
        let dir = self.job_dir(id).context("bad job id")?;
        let raw = tokio::fs::read(dir.join("spec.json"))
            .await
            .with_context(|| format!("reading spec of job {id}"))?;
        Ok(serde_json::from_slice(&raw)?)
    }

    /// Path of an output file of attempt `run`, if `rel` is a plain relative path inside out/.
    pub fn output_path(&self, id: &str, run: Option<&str>, rel: &str) -> Option<PathBuf> {
        let ok = !rel.is_empty()
            && rel.split('/').all(|c| {
                !c.is_empty() && c != "." && c != ".." && !c.chars().any(|ch| ch.is_control())
            });
        if !ok {
            return None;
        }
        Some(self.run_dir(id, run)?.join("out").join(rel))
    }

    /// Delete expired data; returns how many entries were removed:
    /// - job directories and stale temp uploads older than `job_ttl`;
    /// - uploads not used for `upload_ttl` and not pinned by an unfinished job
    ///   (None keeps uploads forever). Pins of jobs whose directory is gone are
    ///   released first.
    pub async fn sweep(
        &self,
        job_ttl: std::time::Duration,
        upload_ttl: Option<std::time::Duration>,
    ) -> usize {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || Self::sweep_blocking(&root, job_ttl, upload_ttl))
            .await
            .unwrap_or(0)
    }

    fn sweep_blocking(
        root: &Path,
        job_ttl: std::time::Duration,
        upload_ttl: Option<std::time::Duration>,
    ) -> usize {
        let older = |p: &Path, ttl: std::time::Duration| {
            std::fs::symlink_metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > ttl)
        };
        let entries = |d: &Path| {
            std::fs::read_dir(d)
                .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        let mut removed = 0;
        for sub in ["jobs", "tmp"] {
            for p in entries(&root.join(sub)) {
                if older(&p, job_ttl) {
                    let r = if p.is_dir() {
                        std::fs::remove_dir_all(&p)
                    } else {
                        std::fs::remove_file(&p)
                    };
                    removed += r.is_ok() as usize;
                }
            }
        }
        let Some(upload_ttl) = upload_ttl else {
            return removed;
        };
        for file in entries(&root.join("files")) {
            let Some(id) = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| {
                    n.strip_suffix(".parquet")
                        .or_else(|| n.strip_suffix(".data"))
                })
                .filter(|id| valid_file_id(id))
            else {
                continue;
            };
            if !older(&file, upload_ttl) {
                continue;
            }
            let pins = root.join("pins").join(id);
            let deleted = Self::with_file_lock(root, id, || {
                // Pins of jobs that no longer exist don't count.
                for pin in entries(&pins) {
                    let job = pin
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|j| root.join("jobs").join(j));
                    if job.is_none_or(|j| !j.is_dir()) {
                        let _ = std::fs::remove_file(&pin);
                    }
                }
                // Re-check under the lock: a re-upload or a new job may have just used it.
                if !entries(&pins).is_empty() || !older(&file, upload_ttl) {
                    return Ok(false);
                }
                let _ = std::fs::remove_dir(&pins);
                std::fs::remove_file(&file).map(|_| true)
            });
            removed += matches!(deleted, Ok(true)) as usize;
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

    fn stream(
        chunks: Vec<&'static [u8]>,
    ) -> impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin {
        futures_util::stream::iter(chunks.into_iter().map(|c| Ok(bytes::Bytes::from_static(c))))
    }

    #[tokio::test]
    async fn uploads_are_content_addressed_and_checked() {
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        let (id, size) = s
            .save_upload(stream(vec![b"PAR1", b"some-bytes", b"PA", b"R1"]), 1024)
            .await
            .unwrap();
        assert_eq!(size, 18);
        assert!(s.file_exists(&id));
        let (id2, _) = s
            .save_upload(stream(vec![b"PAR1some-bytesPAR1"]), 1024)
            .await
            .unwrap();
        assert_eq!(id, id2, "same bytes, same id");
        assert_eq!(
            s.save_upload(stream(vec![b"hello world, not parquet"]), 1024)
                .await,
            Err(UploadError::NotParquet)
        );
        assert_eq!(
            s.save_upload(stream(vec![b"PAR1", &[0u8; 100], b"PAR1"]), 50)
                .await,
            Err(UploadError::TooLarge)
        );
        assert_eq!(
            std::fs::read_dir(dir.join("tmp")).unwrap().count(),
            0,
            "failed uploads leave nothing behind"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    fn age(p: &Path, days: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400);
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    }

    #[tokio::test]
    async fn unused_uploads_expire() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        let (old, _) = s
            .save_upload(stream(vec![b"PAR1old-filePAR1"]), 1024)
            .await
            .unwrap();
        let (used, _) = s
            .save_upload(stream(vec![b"PAR1used-filePAR1"]), 1024)
            .await
            .unwrap();
        let (again, _) = s
            .save_upload(stream(vec![b"PAR1uploaded-againPAR1"]), 1024)
            .await
            .unwrap();
        let (fresh, _) = s
            .save_upload(stream(vec![b"PAR1fresh-filePAR1"]), 1024)
            .await
            .unwrap();
        for id in [&old, &used, &again] {
            age(&s.file_path(id).unwrap(), 10);
        }
        assert!(s.touch_file(&used).await, "a job used it");
        s.save_upload(stream(vec![b"PAR1uploaded-againPAR1"]), 1024)
            .await
            .unwrap();
        assert!(
            !s.touch_file(&"0".repeat(64)).await,
            "unknown files can't be touched"
        );
        std::fs::write(dir.join("files").join("notes.txt"), "not an upload").unwrap();
        age(&dir.join("files").join("notes.txt"), 10);

        assert_eq!(
            s.sweep(day, None).await,
            0,
            "no upload TTL: uploads are kept"
        );
        assert!(s.file_exists(&old));

        assert_eq!(s.sweep(day, Some(7 * day)).await, 1);
        assert!(!s.file_exists(&old), "unused for 10 days, TTL 7: deleted");
        for id in [&used, &again, &fresh] {
            assert!(s.file_exists(id), "recently used uploads are kept");
        }
        assert!(
            dir.join("files").join("notes.txt").exists(),
            "only *.parquet uploads are swept"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn old_job_dirs_expire() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        let (old, new) = (dir.join("jobs").join("old"), dir.join("jobs").join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        age(&old, 8);
        assert_eq!(s.sweep(7 * day, None).await, 1);
        assert!(!old.exists() && new.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn output_paths_stay_inside() {
        let (s, _) = tmp_store();
        let id = uuid::Uuid::new_v4().to_string();
        let run = uuid::Uuid::new_v4().simple().to_string();
        assert!(s
            .output_path(&id, Some(&run), "result.json")
            .unwrap()
            .ends_with(format!("runs/{run}/out/result.json")));
        assert!(
            s.output_path(&id, None, "a/b.csv")
                .unwrap()
                .ends_with(format!("{id}/out/a/b.csv")),
            "legacy layout"
        );
        for bad in ["", "../spec.json", "a/../../x", "/etc/passwd", "a//b"] {
            assert!(s.output_path(&id, Some(&run), bad).is_none(), "{bad}");
        }
        for bad_run in [
            "",
            "..",
            "../../etc",
            &run.to_uppercase(),
            &format!("{run}0"),
        ] {
            assert!(
                s.output_path(&id, Some(bad_run), "x").is_none(),
                "{bad_run}"
            );
        }
        assert!(s.output_path("not-a-uuid", None, "x").is_none());
    }

    async fn job(s: &Store) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        tokio::fs::create_dir_all(s.job_dir(&id).unwrap())
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn uploads_of_any_format_share_one_content_addressed_store() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        // CSV and JSON: only through the format-neutral path, stored as .data.
        let (csv, size, parquet) = s
            .save_upload_any(stream(vec![b"id,amount\n1,10\n"]), 1024)
            .await
            .unwrap();
        assert_eq!((size, parquet), (15, false));
        assert!(dir.join("files").join(format!("{csv}.data")).is_file());
        assert!(
            s.file_exists(&csv) && !s.parquet_exists(&csv),
            "v1 jobs can't read it"
        );
        assert_eq!(
            s.save_upload(stream(vec![b"id,amount\n1,10\n"]), 1024)
                .await,
            Err(UploadError::NotParquet),
            "v1 uploads stay Parquet-only"
        );
        // Parquet through either path: one object, one id.
        let (p1, _, parquet) = s
            .save_upload_any(stream(vec![b"PAR1", b"both-paths", b"PAR1"]), 1024)
            .await
            .unwrap();
        assert!(parquet);
        let (p2, _) = s
            .save_upload(stream(vec![b"PAR1both-pathsPAR1"]), 1024)
            .await
            .unwrap();
        assert_eq!(p1, p2);
        assert!(s.parquet_exists(&p1));
        assert_eq!(
            s.file_path(&p1).unwrap(),
            dir.join("files").join(format!("{p1}.parquet"))
        );
        assert_eq!(
            s.file_path(&csv).unwrap(),
            dir.join("files").join(format!("{csv}.data"))
        );
        assert_eq!(
            s.save_upload_any(stream(vec![b"x"; 3]), 2).await,
            Err(UploadError::TooLarge)
        );
        // Pinning and expiry treat .data like .parquet.
        let j = job(&s).await;
        assert_eq!(
            s.pin_inputs(&j, std::slice::from_ref(&csv)).await.unwrap(),
            Ok(())
        );
        age(&s.file_path(&csv).unwrap(), 30);
        age(&s.file_path(&p1).unwrap(), 30);
        assert_eq!(
            s.sweep(day, Some(7 * day)).await,
            1,
            "only the unpinned Parquet"
        );
        assert!(s.file_exists(&csv), "pinned");
        s.unpin_inputs(&j, std::slice::from_ref(&csv)).await;
        assert_eq!(s.sweep(day, Some(7 * day)).await, 1);
        assert!(!s.file_exists(&csv), "unused .data uploads expire too");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn pinned_uploads_never_expire() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        let (fid, _) = s
            .save_upload(stream(vec![b"PAR1pinnedPAR1"]), 1024)
            .await
            .unwrap();
        let j = job(&s).await;
        assert_eq!(
            s.pin_inputs(&j, std::slice::from_ref(&fid)).await.unwrap(),
            Ok(())
        );
        age(&s.file_path(&fid).unwrap(), 30);
        assert_eq!(s.sweep(day, Some(day)).await, 0);
        assert!(
            s.file_exists(&fid),
            "a queued job's input survives any wait"
        );
        s.unpin_inputs(&j, std::slice::from_ref(&fid)).await;
        assert_eq!(s.sweep(day, Some(day)).await, 1);
        assert!(!s.file_exists(&fid), "unpinned and unused: deleted");

        // Pins of jobs that no longer exist don't keep a file alive.
        let (fid, _) = s
            .save_upload(stream(vec![b"PAR1orphanPAR1"]), 1024)
            .await
            .unwrap();
        let gone = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(dir.join("pins").join(&fid)).unwrap();
        std::fs::write(dir.join("pins").join(&fid).join(&gone), b"").unwrap();
        age(&s.file_path(&fid).unwrap(), 30);
        assert_eq!(s.sweep(day, Some(day)).await, 1);
        assert!(!dir.join("pins").join(&fid).exists());

        assert_eq!(
            s.pin_inputs(&j, std::slice::from_ref(&fid)).await.unwrap(),
            Err(fid.clone()),
            "missing upload"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Sweeps race submissions: a job is accepted if and only if its upload survives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_never_deletes_an_upload_a_job_was_accepted_with() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        for i in 0..200 {
            let body: &'static [u8] =
                Box::leak(format!("PAR1race-{i}PAR1").into_bytes().into_boxed_slice());
            let (fid, _) = s.save_upload(stream(vec![body]), 1024).await.unwrap();
            age(&s.file_path(&fid).unwrap(), 30);
            let j = job(&s).await;
            let (s1, s2, f) = (s.clone(), s.clone(), fid.clone());
            let sweep = tokio::spawn(async move { s1.sweep(day, Some(day)).await });
            let pin = tokio::spawn(async move { s2.pin_inputs(&j, &[f]).await.unwrap() });
            let (_, pinned) = (sweep.await.unwrap(), pin.await.unwrap());
            assert_eq!(
                pinned.is_ok(),
                s.file_exists(&fid),
                "round {i}: accepted={} but file exists={}",
                pinned.is_ok(),
                s.file_exists(&fid)
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Sweeps race re-uploads: an upload that returned an id always left that file in place.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweep_never_deletes_a_file_that_was_just_uploaded_again() {
        let day = std::time::Duration::from_secs(86400);
        let (s, dir) = tmp_store();
        s.init().await.unwrap();
        for i in 0..200 {
            let body: &'static [u8] =
                Box::leak(format!("PAR1again-{i}PAR1").into_bytes().into_boxed_slice());
            let (fid, _) = s.save_upload(stream(vec![body]), 1024).await.unwrap();
            age(&s.file_path(&fid).unwrap(), 30);
            let (s1, s2) = (s.clone(), s.clone());
            let sweep = tokio::spawn(async move { s1.sweep(day, Some(day)).await });
            let up = tokio::spawn(async move { s2.save_upload(stream(vec![body]), 1024).await });
            sweep.await.unwrap();
            let (again, _) = up.await.unwrap().unwrap();
            assert_eq!(again, fid);
            assert!(
                s.file_exists(&fid),
                "round {i}: the upload succeeded, so its file must exist"
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
