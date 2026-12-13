//! What a sandbox run is allowed to see and how much it may use.

use std::path::PathBuf;
use std::time::Duration;

/// Host paths bound read-only into every sandbox (missing ones are skipped).
/// Symlinks such as Debian's `/bin -> usr/bin` are recreated, not followed.
pub const DEFAULT_RUNTIME: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/opt/runtime"];

/// The only parts of the host's /etc a job sees. passwd, group, hosts and
/// hostname are generated, never copied.
pub const DEFAULT_ETC: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/alternatives",
    "/etc/ssl/certs",
];

pub const DEFAULT_PATH: &str = "/opt/runtime/.venv/bin:/usr/local/bin:/usr/bin:/bin";

/// uid/gid the job runs as inside its user namespace.
pub const SANDBOX_UID: u32 = 1000;

#[derive(Clone, Debug)]
pub struct Limits {
    /// Wall-clock limit; the whole process tree is killed when it expires.
    pub timeout: Duration,
    /// Size of the writable /work tmpfs (MiB).
    pub work_mb: u64,
    /// Size of the /tmp and /dev/shm tmpfs (MiB each).
    pub tmp_mb: u64,
    /// Optional RLIMIT_AS (MiB). Prefer a container/cgroup memory limit.
    pub mem_mb: Option<u64>,
    /// Max processes/threads (RLIMIT_NPROC) inside the sandbox.
    pub nproc: u64,
    pub nofile: u64,
    /// Largest file the job may write (MiB).
    pub fsize_mb: u64,
    /// CPU-seconds backstop (RLIMIT_CPU), per process.
    pub cpu_secs: u64,
    /// Bytes of stdout and of stderr kept; the rest is discarded.
    pub output_cap: usize,
    /// Copy-out limits for /work.
    pub out_max_files: usize,
    pub out_max_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            timeout: Duration::from_secs(60),
            work_mb: 256,
            tmp_mb: 64,
            mem_mb: None,
            nproc: 256,
            nofile: 1024,
            fsize_mb: 256,
            cpu_secs: 600,
            output_cap: 1 << 20,
            out_max_files: 100,
            out_max_bytes: 64 << 20,
        }
    }
}

/// Where a file bound into the sandbox comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// An absolute host path, used as-is.
    Path(PathBuf),
    /// `rel` resolved strictly beneath `root` (e.g. a NAS share): `..`,
    /// absolute symlinks and magic links can't leave `root`.
    Beneath { root: PathBuf, rel: PathBuf },
}

/// A host file or directory placed at /input/<name> or /job/<name>.
#[derive(Clone, Debug)]
pub struct Bind {
    pub source: Source,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Landlock,
    Seccomp,
    Sentry,
    Proc,
}

impl Layer {
    pub fn parse(s: &str) -> Option<Layer> {
        match s {
            "landlock" => Some(Layer::Landlock),
            "seccomp" => Some(Layer::Seccomp),
            "sentry" => Some(Layer::Sentry),
            "proc" => Some(Layer::Proc),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub runtime: Vec<PathBuf>,
    pub etc: Vec<PathBuf>,
    pub inputs: Vec<Bind>,
    pub job_files: Vec<Bind>,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Where to copy /work after the job exits (None: discard).
    pub out_dir: Option<PathBuf>,
    pub limits: Limits,
    // Optional layers. Namespaces, the private root, dropped capabilities and
    // rlimits are always on. An enabled layer that can't be set up is an
    // error, never a silent downgrade.
    pub landlock: bool,
    pub seccomp: bool,
    pub sentry: bool,
    /// Mount a /proc for the sandbox's own PID namespace. Off by default:
    /// jobs rarely need it and it widens what code can look at.
    pub proc_fs: bool,
    /// Profiling: unknown syscalls are logged and allowed instead of refused.
    pub learn: bool,
    pub verbose: bool,
}

impl Config {
    pub fn new(argv: Vec<String>) -> Config {
        Config {
            runtime: DEFAULT_RUNTIME.iter().map(PathBuf::from).collect(),
            etc: DEFAULT_ETC.iter().map(PathBuf::from).collect(),
            inputs: Vec::new(),
            job_files: Vec::new(),
            argv,
            env: vec![
                ("PATH".into(), DEFAULT_PATH.into()),
                ("HOME".into(), "/work".into()),
                ("TMPDIR".into(), "/tmp".into()),
                ("LANG".into(), "C.UTF-8".into()),
            ],
            out_dir: None,
            limits: Limits::default(),
            landlock: true,
            seccomp: true,
            sentry: true,
            proc_fs: false,
            learn: false,
            verbose: false,
        }
    }

    pub fn set_layer(&mut self, layer: Layer, on: bool) {
        match layer {
            Layer::Landlock => self.landlock = on,
            Layer::Seccomp => self.seccomp = on,
            Layer::Sentry => self.sentry = on,
            Layer::Proc => self.proc_fs = on,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.argv.is_empty() {
            return Err("no command given".into());
        }
        if self.argv.iter().any(|a| a.contains('\0')) {
            return Err("command contains a NUL byte".into());
        }
        let mut seen = std::collections::HashSet::new();
        for (kind, list) in [("input", &self.inputs), ("job file", &self.job_files)] {
            for b in list {
                if !valid_name(&b.name) {
                    return Err(format!("invalid {kind} name {:?}", b.name));
                }
                if !seen.insert((kind, b.name.clone())) {
                    return Err(format!("duplicate {kind} name {:?}", b.name));
                }
                if let Source::Beneath { rel, .. } = &b.source {
                    if rel.is_absolute() || rel.as_os_str().is_empty() {
                        return Err(format!("{kind} path {rel:?} must be relative to its root"));
                    }
                }
            }
        }
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
                return Err(format!("invalid environment variable {k:?}"));
            }
        }
        if self.limits.timeout.is_zero() || self.limits.work_mb == 0 || self.limits.tmp_mb == 0 {
            return Err("limits must be positive".into());
        }
        if self.learn && !self.seccomp {
            return Err("--learn needs the seccomp layer".into());
        }
        Ok(())
    }
}

/// Names for files under /input and /job: 1-64 of [A-Za-z0-9._-], not
/// starting with a dot, so they can't be `.`, `..` or hidden.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("data.parquet"));
        assert!(valid_name("sales_2024-01.parquet"));
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a b",
            "x\0",
            &"a".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn validate_rejects_bad_configs() {
        let mut c = Config::new(vec![]);
        assert!(c.validate().is_err());
        c.argv = vec!["true".into()];
        assert!(c.validate().is_ok());

        c.inputs.push(Bind {
            source: Source::Path("/x".into()),
            name: "../x".into(),
        });
        assert!(c.validate().is_err());
        c.inputs.clear();

        c.inputs.push(Bind {
            source: Source::Beneath {
                root: "/s".into(),
                rel: "/etc".into(),
            },
            name: "a".into(),
        });
        assert!(c.validate().is_err());
        c.inputs.clear();

        c.inputs.push(Bind {
            source: Source::Path("/x".into()),
            name: "a".into(),
        });
        c.inputs.push(Bind {
            source: Source::Path("/y".into()),
            name: "a".into(),
        });
        assert!(c.validate().is_err(), "duplicate names");
        c.inputs.clear();

        c.env.push(("A=B".into(), "x".into()));
        assert!(c.validate().is_err());
        c.env.pop();

        c.seccomp = false;
        c.learn = true;
        assert!(c.validate().is_err());
    }
}
