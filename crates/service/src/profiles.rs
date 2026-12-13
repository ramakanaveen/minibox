//! Runtime profiles: administrator-approved environments and datasets.
//!
//! A profile names the environment a script sees: a versioned, read-only
//! directory of installed libraries (built by `deploy/build-profile.sh`),
//! the adapter that starts scripts in it, and read-only datasets. Profiles
//! come from one TOML file (`PROFILES_FILE`, default
//! `/etc/minibox/profiles.toml`); a missing file means no profiles.
//!
//! Pinning (docs/script-execution.md, "Settled design decisions"):
//! - a revision is the profile's `version`, fingerprinted by the SHA-256 of
//!   `<environment>/uv.lock`;
//! - a dataset snapshot is the SHA-256 of the file's contents.
//!
//! [`resolve`] records both when a run is admitted; [`verify`] checks them
//! again before every attempt, so a run never silently uses another revision.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_FILE: &str = "/etc/minibox/profiles.toml";

/// Paths every sandbox already sees: a profile placed under (or above) one
/// of them would leak into every job, or expose them through its own mount.
const SHARED_ROOTS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/opt/runtime"];

/// Paths the sandbox builds itself: an environment there would be hidden
/// (mounted over) inside the sandbox.
const SANDBOX_PATHS: &[&str] = &[
    "/tmp", "/var/tmp", "/work", "/input", "/job", "/dev", "/etc", "/proc",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Adapter {
    /// Python: the script defines `main(params)`; its return value is the result.
    PythonMain,
}

impl Adapter {
    /// The job file the submitted script is stored as.
    pub fn script_file(self) -> &'static str {
        match self {
            Adapter::PythonMain => "script.py",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub version: String,
    pub adapter: Adapter,
    pub environment: PathBuf,
    /// Modules the environment must import (checked when it is built).
    pub imports: Vec<String>,
    /// Default timeout for this profile.
    pub timeout_s: Option<u64>,
    /// Most a caller may ask for (never above the deployment's MAX_TIMEOUT_S).
    pub max_timeout_s: Option<u64>,
    /// Only for the named API keys in `allowed_keys`.
    pub restricted: bool,
    pub allowed_keys: Vec<String>,
    /// name in /input -> host file, in name order.
    pub datasets: Vec<(String, PathBuf)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileFormat {
    #[serde(default)]
    profiles: BTreeMap<String, RawProfile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    version: String,
    adapter: Adapter,
    environment: PathBuf,
    #[serde(default)]
    imports: Vec<String>,
    timeout_s: Option<u64>,
    max_timeout_s: Option<u64>,
    #[serde(default)]
    restricted: bool,
    #[serde(default)]
    allowed_keys: Vec<String>,
    #[serde(default)]
    datasets: BTreeMap<String, PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Profiles {
    by_name: BTreeMap<String, Profile>,
}

/// What a run was admitted with: checked again before every attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub profile: String,
    pub version: String,
    pub lock_sha256: String,
    /// SHA-256 of the environment's build manifest ([`MANIFEST`]), which
    /// records the installed packages and a digest of their files.
    pub manifest_sha256: String,
    /// dataset name -> SHA-256 of its contents.
    pub datasets: BTreeMap<String, String>,
}

fn plain_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Absolute, with no `.`/`..` components and not `/`.
fn clean_absolute(p: &Path) -> bool {
    p.is_absolute()
        && p.components().count() > 1
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Profiles {
    /// Load `path`; a missing file means no profiles. `data_dir` (if any)
    /// must not overlap a profile's paths.
    pub fn load(path: &Path, data_dir: Option<&Path>) -> Result<Profiles> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                Self::parse(&text, data_dir).with_context(|| format!("in {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Profiles::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(text: &str, data_dir: Option<&Path>) -> Result<Profiles> {
        let file: FileFormat = toml::from_str(text)?;
        let mut by_name = BTreeMap::new();
        for (name, raw) in file.profiles {
            let p =
                Self::check(&name, raw, data_dir).with_context(|| format!("profile {name:?}"))?;
            by_name.insert(name, p);
        }
        Ok(Profiles { by_name })
    }

    fn check(name: &str, raw: RawProfile, data_dir: Option<&Path>) -> Result<Profile> {
        if !plain_name(name) {
            bail!("profile names may contain letters, digits, '-', '_' and '.'");
        }
        if !plain_name(&raw.version) {
            bail!(
                "version {:?}: letters, digits, '-', '_' and '.' only",
                raw.version
            );
        }
        let mut forbidden: Vec<PathBuf> = SHARED_ROOTS.iter().map(PathBuf::from).collect();
        forbidden.extend(data_dir.map(Path::to_path_buf));
        let check_path = |what: &str, p: &Path| -> Result<()> {
            if !clean_absolute(p) {
                bail!(
                    "{what} {} must be an absolute path without . or ..",
                    p.display()
                );
            }
            if let Some(f) = forbidden.iter().find(|f| overlaps(p, f)) {
                bail!(
                    "{what} {} overlaps {}, which every sandbox (or the service) already uses; \
                     put profiles in their own directory such as /opt/minibox-profiles",
                    p.display(),
                    f.display()
                );
            }
            Ok(())
        };
        check_path("environment", &raw.environment)?;
        if let Some(f) = SANDBOX_PATHS
            .iter()
            .find(|f| raw.environment.starts_with(f))
        {
            bail!(
                "environment {} is under {f}, which the sandbox mounts over; \
                 put profiles in their own directory such as /opt/minibox-profiles",
                raw.environment.display()
            );
        }
        let mut datasets = Vec::new();
        for (dname, path) in raw.datasets {
            if !minibox::valid_name(&dname) {
                bail!("dataset name {dname:?} is not a plain file name");
            }
            check_path(&format!("dataset {dname:?}"), &path)?;
            if overlaps(&path, &raw.environment) {
                bail!("dataset {dname:?} overlaps the environment");
            }
            datasets.push((dname, path));
        }
        if let (Some(t), Some(max)) = (raw.timeout_s, raw.max_timeout_s) {
            if t > max {
                bail!("timeout_s ({t}) is above max_timeout_s ({max})");
            }
        }
        if raw.timeout_s == Some(0) || raw.max_timeout_s == Some(0) {
            bail!("timeouts must be at least 1 second");
        }
        if !raw.restricted && !raw.allowed_keys.is_empty() {
            bail!("allowed_keys only applies to restricted profiles (set restricted = true)");
        }
        for m in &raw.imports {
            let ok = !m.is_empty()
                && m.split('.').all(|part| {
                    !part.is_empty()
                        && !part.starts_with(|c: char| c.is_ascii_digit())
                        && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                });
            if !ok {
                bail!("imports: {m:?} is not a module name");
            }
        }
        Ok(Profile {
            name: name.to_string(),
            version: raw.version,
            adapter: raw.adapter,
            environment: raw.environment,
            imports: raw.imports,
            timeout_s: raw.timeout_s,
            max_timeout_s: raw.max_timeout_s,
            restricted: raw.restricted,
            allowed_keys: raw.allowed_keys,
            datasets,
        })
    }

    /// An unconfigured python-main profile for checking a freshly built
    /// environment (`boxd check-env`), validated like configured ones.
    pub fn for_check(environment: &Path, imports: Vec<String>) -> Result<Profile> {
        let raw = RawProfile {
            version: "check".into(),
            adapter: Adapter::PythonMain,
            environment: environment.to_path_buf(),
            imports,
            timeout_s: None,
            max_timeout_s: None,
            restricted: false,
            allowed_keys: vec![],
            datasets: BTreeMap::new(),
        };
        Self::check("check-env", raw, None)
    }

    pub fn get(&self, name: &str) -> Option<&Profile> {
        self.by_name.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }
}

/// The timeout for a run: the caller's request, else the profile's default,
/// else the deployment's; never above the profile's or deployment's cap.
pub fn timeout(
    p: &Profile,
    requested: Option<u64>,
    default_s: u64,
    max_s: u64,
) -> std::result::Result<u64, String> {
    let cap = p.max_timeout_s.map_or(max_s, |m| m.min(max_s));
    let t = requested.or(p.timeout_s).unwrap_or(default_s);
    if t == 0 {
        return Err("timeout must be at least 1 second".into());
    }
    if t > cap {
        return Err(format!(
            "timeout {t}s is above the limit of {cap}s for profile {:?}",
            p.name
        ));
    }
    Ok(t)
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[derive(Serialize, Deserialize, PartialEq)]
struct CacheEntry {
    path: PathBuf,
    size: u64,
    mtime_ns: i128,
    inode: u64,
    sha256: String,
}

/// SHA-256 of a dataset file, using `cache` (a directory) to skip rehashing
/// files whose path, size, modification time and inode haven't changed.
pub fn dataset_sha256(path: &Path, cache: Option<&Path>) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let key = |sha256: String| CacheEntry {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
        inode: meta.ino(),
        sha256,
    };
    let Some(cache) = cache else {
        return sha256_file(path);
    };
    let entry_path = cache.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()))
    ));
    if let Some(e) = std::fs::read(&entry_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<CacheEntry>(&raw).ok())
    {
        if e == key(e.sha256.clone()) {
            return Ok(e.sha256);
        }
    }
    let sha = sha256_file(path)?;
    // Best effort: a cache that can't be written only costs a rehash next time.
    let _ = std::fs::create_dir_all(cache).and_then(|_| {
        let tmp = cache.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, serde_json::to_vec(&key(sha.clone()))?)?;
        std::fs::rename(&tmp, &entry_path)
    });
    Ok(sha)
}

/// The build manifest `deploy/build-profile.sh` writes as the last step of
/// a successful build. Its presence marks the environment complete.
pub const MANIFEST: &str = "minibox-profile.json";
/// Present while `deploy/build-profile.sh` owns the directory; removed only
/// after the tree is read-only and the manifest is in place.
pub const BUILD_MARKER: &str = ".minibox-build-in-progress";
const MAX_MANIFEST_BYTES: u64 = 4 << 20;

/// The fields of a build manifest that are checked; it records more
/// (Python version, packages, wheel and native-library hashes, build time).
#[derive(Deserialize)]
struct Manifest {
    profile: String,
    version: String,
    lock_sha256: String,
}

/// Whether `dir` can still be changed: any write permission bit set, on a
/// filesystem that isn't mounted read-only. (Read-only volumes, such as a
/// Kubernetes `readOnly` mount, often keep `rwx` mode bits but can't change.)
fn writable(dir: &Path) -> std::result::Result<bool, String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if meta.permissions().mode() & 0o222 == 0 {
        return Ok(false);
    }
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and st a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(format!(
            "{}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(st.f_flag & libc::ST_RDONLY == 0)
}

/// The environment's revision: (uv.lock SHA-256, manifest SHA-256).
fn revision(p: &Profile) -> std::result::Result<(String, String), String> {
    if !p.environment.is_dir() {
        return Err(format!(
            "{} is not installed (build it with deploy/build-profile.sh)",
            p.environment.display()
        ));
    }
    if p.environment.join(BUILD_MARKER).exists() {
        return Err(format!(
            "{} is still being built, or its build didn't finish",
            p.environment.display()
        ));
    }
    // Published means read-only: the build removes the top directory's write
    // bits last. A writable one is mid-publication (or was tampered with).
    if writable(&p.environment)? {
        return Err(format!(
            "{} is still writable, so it isn't published yet (an interrupted \
             build finishes publishing when deploy/build-profile.sh is run again)",
            p.environment.display()
        ));
    }
    let manifest_path = p.environment.join(MANIFEST);
    let raw = match std::fs::File::open(&manifest_path) {
        Ok(f) => {
            let mut raw = Vec::new();
            f.take(MAX_MANIFEST_BYTES)
                .read_to_end(&mut raw)
                .map_err(|e| e.to_string())?;
            raw
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "{} has no {MANIFEST}: not installed, or its build didn't finish \
                 (build it with deploy/build-profile.sh)",
                p.environment.display()
            ))
        }
        Err(e) => return Err(format!("{}: {e}", manifest_path.display())),
    };
    let m: Manifest = serde_json::from_slice(&raw).map_err(|e| {
        format!(
            "{} is not a valid build manifest: {e}",
            manifest_path.display()
        )
    })?;
    if (m.profile.as_str(), m.version.as_str()) != (p.name.as_str(), p.version.as_str()) {
        return Err(format!(
            "{} was built as profile {:?} version {:?}, not {:?} version {:?}",
            p.environment.display(),
            m.profile,
            m.version,
            p.name,
            p.version
        ));
    }
    let lock = sha256_file(&p.environment.join("uv.lock"))
        .map_err(|e| format!("{}/uv.lock: {e}", p.environment.display()))?;
    if lock != m.lock_sha256 {
        return Err("its uv.lock differs from the one it was built from".into());
    }
    Ok((lock, hex::encode(Sha256::digest(&raw))))
}

/// Record the revision and dataset snapshots a run is admitted with.
pub fn resolve(p: &Profile, cache: Option<&Path>) -> Result<Resolved> {
    let (lock_sha256, manifest_sha256) = revision(p).map_err(|e| {
        anyhow::anyhow!(
            "profile {:?} version {:?} is unavailable: {e}",
            p.name,
            p.version
        )
    })?;
    let mut datasets = BTreeMap::new();
    for (name, path) in &p.datasets {
        let sha = dataset_sha256(path, cache).with_context(|| {
            format!(
                "profile {:?}: dataset {name:?} ({}) is unavailable",
                p.name,
                path.display()
            )
        })?;
        datasets.insert(name.clone(), sha);
    }
    Ok(Resolved {
        profile: p.name.clone(),
        version: p.version.clone(),
        lock_sha256,
        manifest_sha256,
        datasets,
    })
}

/// Check, before an attempt, that the profile still provides exactly what
/// the run was admitted with. The error says what is unavailable.
pub fn verify(
    current: Option<&Profile>,
    r: &Resolved,
    cache: Option<&Path>,
) -> std::result::Result<(), String> {
    let unavailable = |why: String| {
        Err(format!(
            "profile revision unavailable: {} version {}: {why}",
            r.profile, r.version
        ))
    };
    let Some(p) = current else {
        return unavailable("the profile is no longer configured".into());
    };
    if p.version != r.version {
        return unavailable(format!("the configured version is now {}", p.version));
    }
    match revision(p) {
        Ok((lock, manifest)) if lock == r.lock_sha256 && manifest == r.manifest_sha256 => {}
        Ok(_) => return unavailable("its environment was rebuilt or changed".into()),
        Err(e) => return unavailable(e),
    }
    let configured: Vec<&String> = p.datasets.iter().map(|(n, _)| n).collect();
    let admitted: Vec<&String> = r.datasets.keys().collect();
    if configured != admitted {
        return unavailable("its datasets were reconfigured".into());
    }
    for ((name, path), (_, sha)) in p.datasets.iter().zip(&r.datasets) {
        match dataset_sha256(path, cache) {
            Ok(now) if &now == sha => {}
            Ok(_) => {
                return Err(format!(
                    "dataset snapshot unavailable: {name} ({}) has changed",
                    path.display()
                ))
            }
            Err(e) => {
                return Err(format!(
                    "dataset snapshot unavailable: {name} ({}): {e}",
                    path.display()
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let env = self.0.join("env");
            let _ = std::fs::set_permissions(env, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp() -> Tmp {
        let d = std::env::temp_dir().join(format!("boxd-profiles-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    const GOOD: &str = r#"
[profiles.quant-demo]
version = "1"
adapter = "python-main"
environment = "/opt/minibox-profiles/quant-demo/1"
imports = ["QuantLib", "a.b_c"]
timeout_s = 30
max_timeout_s = 60

[profiles.quant-demo.datasets]
"market.json" = "/srv/snapshots/demo-001/market.json"

[profiles.secret]
version = "2024-06.1"
adapter = "python-main"
environment = "/opt/minibox-profiles/secret/2024-06.1"
restricted = true
allowed_keys = ["batch"]
"#;

    #[test]
    fn parses_a_valid_file() {
        let ps = Profiles::parse(GOOD, Some(Path::new("/data"))).unwrap();
        assert_eq!(ps.names().collect::<Vec<_>>(), ["quant-demo", "secret"]);
        let p = ps.get("quant-demo").unwrap();
        assert_eq!(p.adapter, Adapter::PythonMain);
        assert_eq!(
            p.datasets,
            [(
                "market.json".into(),
                "/srv/snapshots/demo-001/market.json".into()
            )]
        );
        assert!(ps.get("secret").unwrap().restricted);
        assert!(ps.get("nope").is_none());
    }

    #[test]
    fn a_missing_file_means_no_profiles() {
        let ps = Profiles::load(Path::new("/definitely/not/here.toml"), None).unwrap();
        assert_eq!(ps.names().count(), 0);
    }

    #[test]
    fn rejects_unsafe_or_unclear_configuration() {
        let base = |extra: &str, env: &str| {
            format!(
                "[profiles.p]\nversion = \"1\"\nadapter = \"python-main\"\nenvironment = \"{env}\"\n{extra}"
            )
        };
        let cases = [
            (base("", "/usr/local/profiles/p/1"), "overlaps /usr"),
            (base("", "/opt/runtime/p"), "overlaps /opt/runtime"),
            (base("", "/opt"), "overlaps /opt/runtime"),
            (base("", "/tmp/profiles/p/1"), "the sandbox mounts over"),
            (base("", "/etc/minibox/p/1"), "the sandbox mounts over"),
            (base("", "/data/profiles/p"), "overlaps /data"),
            (base("", "relative/p"), "absolute"),
            (base("", "/opt/minibox-profiles/../runtime"), "absolute"),
            (
                base(
                    "[profiles.p.datasets]\n\"m.json\" = \"/opt/minibox-profiles/p/1/m.json\"",
                    "/opt/minibox-profiles/p/1",
                ),
                "overlaps the environment",
            ),
            (
                base(
                    "[profiles.p.datasets]\n\"../x\" = \"/srv/x\"",
                    "/opt/minibox-profiles/p/1",
                ),
                "plain file name",
            ),
            (
                base(
                    "timeout_s = 90\nmax_timeout_s = 60",
                    "/opt/minibox-profiles/p/1",
                ),
                "above max_timeout_s",
            ),
            (
                base("allowed_keys = [\"k\"]", "/opt/minibox-profiles/p/1"),
                "restricted",
            ),
            (
                base("imports = [\"os; rm\"]", "/opt/minibox-profiles/p/1"),
                "module name",
            ),
            (
                base("interpreter = \"/bin/sh\"", "/opt/minibox-profiles/p/1"),
                "unknown field",
            ),
            (
                base("", "/opt/minibox-profiles/p/1").replace("python-main", "bash"),
                "unknown variant",
            ),
        ];
        for (text, want) in cases {
            let err = format!(
                "{:#}",
                Profiles::parse(&text, Some(Path::new("/data"))).unwrap_err()
            );
            assert!(err.contains(want), "expected {want:?} in: {err}\n{text}");
        }
    }

    /// What deploy/build-profile.sh writes (the checked fields plus some others).
    fn write_manifest(env: &Path, name: &str, version: &str, installed: &str) {
        let m = serde_json::json!({
            "format": 1, "profile": name, "version": version,
            "lock_sha256": sha256_file(&env.join("uv.lock")).unwrap(),
            "python": "3.11.2", "packages": {}, "installed_sha256": installed,
        });
        std::fs::write(env.join(MANIFEST), m.to_string()).unwrap();
    }

    /// Publish (or unpublish) an environment the way the build does: the top
    /// directory's write bits.
    fn set_published(env: &Path, published: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mode = if published { 0o555 } else { 0o755 };
        std::fs::set_permissions(env, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn profile(t: &Tmp) -> Profile {
        let env = t.0.join("env");
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("uv.lock"), "lock v1").unwrap();
        write_manifest(&env, "p", "1", "installed v1");
        set_published(&env, true);
        std::fs::write(t.0.join("market.json"), r#"{"EUR":{"EURUSD":"1.0850"}}"#).unwrap();
        Profile {
            name: "p".into(),
            version: "1".into(),
            adapter: Adapter::PythonMain,
            environment: env,
            imports: vec![],
            timeout_s: Some(30),
            max_timeout_s: Some(60),
            restricted: false,
            allowed_keys: vec![],
            datasets: vec![("market.json".into(), t.0.join("market.json"))],
        }
    }

    #[test]
    fn a_run_keeps_the_revision_and_snapshot_it_was_admitted_with() {
        let t = tmp();
        let p = profile(&t);
        let r = resolve(&p, None).unwrap();
        assert_eq!(
            r.lock_sha256,
            sha256_file(&p.environment.join("uv.lock")).unwrap()
        );
        assert!(r.datasets.contains_key("market.json"));
        assert_eq!(verify(Some(&p), &r, None), Ok(()));

        let mut newer = p.clone();
        newer.version = "2".into();
        assert!(verify(Some(&newer), &r, None)
            .unwrap_err()
            .contains("profile revision unavailable"));
        assert!(verify(None, &r, None)
            .unwrap_err()
            .contains("no longer configured"));

        std::fs::write(p.environment.join("uv.lock"), "lock v1 changed in place").unwrap();
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("uv.lock differs"));
        std::fs::write(p.environment.join("uv.lock"), "lock v1").unwrap();
        assert_eq!(verify(Some(&p), &r, None), Ok(()));

        // Same uv.lock, different library contents (e.g. a rebuilt local
        // library): the manifest differs, so the run won't use it.
        write_manifest(&p.environment, "p", "1", "installed v1, rebuilt");
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("rebuilt or changed"));
        write_manifest(&p.environment, "p", "1", "installed v1");
        assert_eq!(verify(Some(&p), &r, None), Ok(()));

        // An environment built for another profile or version is refused.
        write_manifest(&p.environment, "p", "2", "installed v1");
        assert!(format!("{:#}", resolve(&p, None).unwrap_err()).contains("was built as profile"));
        write_manifest(&p.environment, "p", "1", "installed v1");
        // Mid-publication (manifest in place, marker gone, top directory still
        // writable) is not published yet: it was accepted before.
        set_published(&p.environment, false);
        assert!(format!("{:#}", resolve(&p, None).unwrap_err()).contains("still writable"));
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("still writable"));
        set_published(&p.environment, true);
        assert_eq!(verify(Some(&p), &r, None), Ok(()));
        set_published(&p.environment, false);
        // A build still in progress (marker present, even with a manifest) is never used.
        std::fs::write(p.environment.join(BUILD_MARKER), "").unwrap();
        assert!(format!("{:#}", resolve(&p, None).unwrap_err()).contains("still being built"));
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("still being built"));
        std::fs::remove_file(p.environment.join(BUILD_MARKER)).unwrap();
        // A build that didn't finish (no manifest) is never used.
        std::fs::remove_file(p.environment.join(MANIFEST)).unwrap();
        set_published(&p.environment, true);
        assert!(format!("{:#}", resolve(&p, None).unwrap_err()).contains("didn't finish"));
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("didn't finish"));
        set_published(&p.environment, false);
        write_manifest(&p.environment, "p", "1", "installed v1");
        set_published(&p.environment, true);

        std::fs::write(t.0.join("market.json"), r#"{"EUR":{"EURUSD":"1.2000"}}"#).unwrap();
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("dataset snapshot unavailable"));
        std::fs::remove_file(t.0.join("market.json")).unwrap();
        assert!(verify(Some(&p), &r, None)
            .unwrap_err()
            .contains("dataset snapshot unavailable"));
        assert!(
            resolve(&p, None).is_err(),
            "can't admit a run without its dataset"
        );

        set_published(&p.environment, false);
        std::fs::remove_file(p.environment.join("uv.lock")).unwrap();
        set_published(&p.environment, true);
        assert!(format!("{:#}", resolve(&p, None).unwrap_err()).contains("uv.lock"));
    }

    #[test]
    fn dataset_hashes_are_cached_by_file_identity() {
        let t = tmp();
        let p = profile(&t);
        let cache = t.0.join("cache");
        let file = &p.datasets[0].1;
        let first = dataset_sha256(file, Some(&cache)).unwrap();
        assert_eq!(first, sha256_file(file).unwrap());
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1, "cached");
        // Same identity: the cached hash is used (proved by planting a fake one).
        let entry = std::fs::read_dir(&cache)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut e: CacheEntry = serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
        e.sha256 = "cached".into();
        std::fs::write(&entry, serde_json::to_vec(&e).unwrap()).unwrap();
        assert_eq!(dataset_sha256(file, Some(&cache)).unwrap(), "cached");
        // Rewritten file (new size/mtime): rehashed.
        std::fs::write(file, r#"{"EUR":{"EURUSD":"1.2"}}"#).unwrap();
        let after = dataset_sha256(file, Some(&cache)).unwrap();
        assert_eq!(after, sha256_file(file).unwrap());
        assert_ne!(after, first);
        assert!(
            dataset_sha256(&t.0, None).is_err(),
            "directories are not datasets"
        );
    }

    #[test]
    fn timeouts_follow_the_profile_and_the_deployment() {
        let t = tmp();
        let mut p = profile(&t); // default 30, max 60
        assert_eq!(timeout(&p, None, 10, 300), Ok(30), "profile default");
        assert_eq!(timeout(&p, Some(5), 10, 300), Ok(5), "caller may lower it");
        assert_eq!(
            timeout(&p, Some(60), 10, 300),
            Ok(60),
            "up to the profile cap"
        );
        assert!(
            timeout(&p, Some(61), 10, 300)
                .unwrap_err()
                .contains("limit of 60s"),
            "rejected, not clamped"
        );
        assert!(
            timeout(&p, Some(50), 10, 40)
                .unwrap_err()
                .contains("limit of 40s"),
            "deployment cap wins"
        );
        assert!(timeout(&p, Some(0), 10, 300).is_err());
        p.timeout_s = None;
        p.max_timeout_s = None;
        assert_eq!(timeout(&p, None, 10, 300), Ok(10), "deployment default");
        assert_eq!(timeout(&p, Some(300), 10, 300), Ok(300));
    }
}
