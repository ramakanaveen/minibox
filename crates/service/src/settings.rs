//! Configuration, read from environment variables.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Shared storage for uploads, job directories and the queue (a volume,
    /// PVC or NAS mount visible to the API and every worker).
    pub data_dir: PathBuf,
    pub bind: String,
    /// Accepted bearer tokens. Empty = no auth (development only; logged loudly).
    pub api_keys: Vec<ApiKey>,
    pub max_upload_bytes: u64,
    pub max_code_bytes: usize,
    pub max_inputs: usize,
    /// Reject new jobs with 429 when this many are waiting.
    pub max_queue: usize,
    pub minibox_bin: PathBuf,
    /// Read-only root that `share_path` inputs are resolved beneath (a NAS mount).
    pub share_root: Option<PathBuf>,
    /// Concurrent sandboxes per worker. Keep 1 when the container's memory
    /// limit is meant to be the per-job limit.
    pub slots: usize,
    pub default_timeout_s: u64,
    pub max_timeout_s: u64,
    pub max_attempts: i64,
    pub job_ttl_s: u64,
    /// Delete uploads not used (uploaded again or referenced by a job) for this many days; 0 = keep forever.
    pub upload_ttl_days: u64,
    pub work_mb: u64,
    pub tmp_mb: u64,
    pub mem_mb: Option<u64>,
    pub nproc: u64,
    /// Layers `minibox check` must report before a worker takes jobs.
    pub required_layers: Vec<String>,
    /// Runtime profiles (TOML). A missing file means no profiles.
    pub profiles_file: PathBuf,
}

/// One `API_KEYS` entry: `secret`, or `name:secret` for a named key (needed
/// for restricted profiles, which list the key names they allow).
#[derive(Clone, Debug, PartialEq)]
pub struct ApiKey {
    pub name: Option<String>,
    pub secret: String,
}

impl ApiKey {
    /// `name:secret` if the part before the first `:` is a plain name
    /// (letters, digits, `-`, `_`, `.`), otherwise the whole entry is the secret.
    pub fn parse(entry: &str) -> ApiKey {
        if let Some((name, secret)) = entry.split_once(':') {
            let plain = !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
            if plain && !secret.is_empty() {
                return ApiKey {
                    name: Some(name.to_string()),
                    secret: secret.to_string(),
                };
            }
        }
        ApiKey {
            name: None,
            secret: entry.to_string(),
        }
    }
}

impl From<&str> for ApiKey {
    fn from(s: &str) -> ApiKey {
        ApiKey::parse(s)
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match var(name) {
        Some(v) => v
            .trim()
            .parse()
            .ok()
            .with_context(|| format!("{name} must be a number, got {v:?}")),
        None => Ok(default),
    }
}

impl Settings {
    pub fn from_env() -> Result<Settings> {
        let s = Settings {
            data_dir: var("DATA_DIR").unwrap_or_else(|| "/data".into()).into(),
            bind: var("BIND").unwrap_or_else(|| "0.0.0.0:8080".into()),
            api_keys: var("API_KEYS")
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(ApiKey::parse)
                        .collect()
                })
                .unwrap_or_default(),
            max_upload_bytes: num::<u64>("MAX_UPLOAD_MB", 2048)? << 20,
            max_code_bytes: num::<usize>("MAX_CODE_KB", 256)? << 10,
            max_inputs: num("MAX_INPUTS", 16)?,
            max_queue: num("MAX_QUEUE", 10_000)?,
            minibox_bin: var("MINIBOX_BIN")
                .unwrap_or_else(|| "/usr/local/bin/minibox".into())
                .into(),
            share_root: var("SHARE_ROOT").map(PathBuf::from),
            slots: num("WORKER_SLOTS", 1)?,
            default_timeout_s: num("DEFAULT_TIMEOUT_S", 60)?,
            max_timeout_s: num("MAX_TIMEOUT_S", 300)?,
            max_attempts: num("MAX_ATTEMPTS", 3)?,
            job_ttl_s: num("JOB_TTL_S", 7 * 24 * 3600)?,
            upload_ttl_days: num("UPLOAD_TTL_DAYS", 7)?,
            work_mb: num("SANDBOX_WORK_MB", 512)?,
            tmp_mb: num("SANDBOX_TMP_MB", 256)?,
            mem_mb: var("SANDBOX_MEM_MB")
                .map(|v| v.parse())
                .transpose()
                .context("SANDBOX_MEM_MB")?,
            nproc: num("SANDBOX_NPROC", 256)?,
            required_layers: var("REQUIRED_LAYERS")
                .unwrap_or_else(|| "namespaces,landlock,seccomp,sentry".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            profiles_file: var("PROFILES_FILE")
                .unwrap_or_else(|| crate::profiles::DEFAULT_FILE.into())
                .into(),
        };
        s.validate()?;
        Ok(s)
    }

    /// How long an unused upload is kept, or None to keep uploads forever.
    pub fn upload_ttl(&self) -> Option<std::time::Duration> {
        (self.upload_ttl_days > 0)
            .then(|| std::time::Duration::from_secs(self.upload_ttl_days * 24 * 3600))
    }

    pub fn validate(&self) -> Result<()> {
        if self.slots == 0 || self.max_timeout_s == 0 || self.default_timeout_s > self.max_timeout_s
        {
            bail!("WORKER_SLOTS must be >= 1 and DEFAULT_TIMEOUT_S <= MAX_TIMEOUT_S");
        }
        for l in &self.required_layers {
            if !["namespaces", "landlock", "seccomp", "sentry", "proc"].contains(&l.as_str()) {
                bail!("REQUIRED_LAYERS: unknown layer {l:?}");
            }
        }
        Ok(())
    }

    /// Defaults for tests: everything local, no auth.
    pub fn for_tests(data_dir: PathBuf, minibox_bin: PathBuf) -> Settings {
        Settings {
            data_dir,
            bind: "127.0.0.1:0".into(),
            api_keys: Vec::new(),
            max_upload_bytes: 64 << 20,
            max_code_bytes: 64 << 10,
            max_inputs: 4,
            max_queue: 1000,
            minibox_bin,
            share_root: None,
            slots: 2,
            default_timeout_s: 30,
            max_timeout_s: 60,
            max_attempts: 3,
            job_ttl_s: 3600,
            upload_ttl_days: 7,
            work_mb: 64,
            tmp_mb: 64,
            mem_mb: None,
            nproc: 256,
            required_layers: vec![
                "namespaces".into(),
                "landlock".into(),
                "seccomp".into(),
                "sentry".into(),
            ],
            profiles_file: crate::profiles::DEFAULT_FILE.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_values() {
        let mut s = Settings::for_tests("/d".into(), "/m".into());
        assert!(s.validate().is_ok());
        s.required_layers.push("magic".into());
        assert!(s.validate().is_err());
        s.required_layers.pop();
        s.default_timeout_s = 999;
        assert!(s.validate().is_err());
    }

    #[test]
    fn api_keys_may_be_named() {
        assert_eq!(
            ApiKey::parse("batch:s3cret"),
            ApiKey {
                name: Some("batch".into()),
                secret: "s3cret".into()
            }
        );
        for unnamed in ["plain-secret", ":x", "a b:x", "name:", "x/y:z"] {
            assert_eq!(ApiKey::parse(unnamed).name, None, "{unnamed}");
            assert_eq!(ApiKey::parse(unnamed).secret, unnamed);
        }
        assert_eq!(
            ApiKey::parse("k:a:b").secret,
            "a:b",
            "only the first ':' separates"
        );
    }

    #[test]
    fn upload_ttl() {
        let mut s = Settings::for_tests("/d".into(), "/m".into());
        s.upload_ttl_days = 3;
        assert_eq!(
            s.upload_ttl(),
            Some(std::time::Duration::from_secs(3 * 86400))
        );
        s.upload_ttl_days = 0;
        assert_eq!(s.upload_ttl(), None, "0 keeps uploads forever");
    }
}
