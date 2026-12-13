//! Builds the sandbox's private filesystem view inside its mount namespace.
//!
//! Every host path is opened (O_PATH) first, inside the fresh mount namespace
//! but before anything is mounted, then bound in through `/proc/self/fd/N`, so
//! nothing is looked up by name once the view starts changing. The final layout:
//!
//! ```text
//! /usr /bin /lib ... /opt/runtime   host runtime, read-only, nosuid, nodev
//! /etc                              a few host files + generated passwd/group/hosts
//! /dev/{null,zero,random,urandom}   device binds; /dev/shm tmpfs
//! /input/<name>                     job inputs, read-only, noexec
//! /job/<name>                       the job's code, read-only, noexec
//! /work                             writable tmpfs (size-capped), copied out afterwards
//! /tmp  (/var/tmp -> /tmp)          writable tmpfs (size-capped)
//! /proc                             only with Config::proc_fs
//! ```
//! The root itself is a read-only tmpfs; the host root is unmounted after
//! `pivot_root`, so nothing else of the host is reachable.

use crate::config::{Bind, Config, Source, SANDBOX_UID};
use crate::sys::{self, check, cpath, cstr, last_err};
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// Where the new root is assembled (inside our private mount namespace, so
/// the host's /tmp is untouched).
const STAGING: &str = "/tmp";

pub enum Entry {
    Symlink {
        path: PathBuf,
        target: PathBuf,
    },
    Node {
        path: PathBuf,
        fd: OwnedFd,
        dir: bool,
    },
}

pub struct Named {
    pub name: String,
    pub fd: OwnedFd,
    pub dir: bool,
}

/// Every host object the sandbox will see, opened up-front.
pub struct Prepared {
    pub runtime: Vec<Entry>,
    pub etc: Vec<Entry>,
    pub inputs: Vec<Named>,
    pub job: Vec<Named>,
    pub devs: Vec<(&'static str, OwnedFd, bool)>,
}

fn open_entry(path: &Path) -> Result<Option<Entry>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(Some(Entry::Symlink {
            path: path.to_path_buf(),
            target,
        }));
    }
    let fd = sys::openat2(
        libc::AT_FDCWD,
        path,
        libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        0,
        0,
    )
    .map_err(|e| {
        format!(
            "open {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(e)
        )
    })?;
    Ok(Some(Entry::Node {
        path: path.to_path_buf(),
        fd,
        dir: meta.is_dir(),
    }))
}

fn is_dir_fd(fd: &OwnedFd) -> Result<bool, String> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, "fstat")?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => Ok(true),
        libc::S_IFREG => Ok(false),
        _ => Err("not a regular file or directory".into()),
    }
}

fn open_bind(b: &Bind, allow_dir: bool) -> Result<Named, String> {
    let fd = match &b.source {
        Source::Path(p) => sys::openat2(libc::AT_FDCWD, p, libc::O_PATH | libc::O_CLOEXEC, 0, 0)
            .map_err(|e| format!("{}: {}", p.display(), std::io::Error::from_raw_os_error(e)))?,
        Source::Beneath { root, rel } => {
            let rootfd = sys::openat2(
                libc::AT_FDCWD,
                root,
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                0,
                0,
            )
            .map_err(|e| {
                format!(
                    "{}: {}",
                    root.display(),
                    std::io::Error::from_raw_os_error(e)
                )
            })?;
            sys::openat2(
                rootfd.as_raw_fd(),
                rel,
                libc::O_PATH | libc::O_CLOEXEC,
                0,
                sys::RESOLVE_BENEATH | sys::RESOLVE_NO_MAGICLINKS,
            )
            .map_err(|e| match e {
                libc::EXDEV | libc::ELOOP => {
                    format!("{}: escapes {}", rel.display(), root.display())
                }
                e => format!(
                    "{}: {}",
                    rel.display(),
                    std::io::Error::from_raw_os_error(e)
                ),
            })?
        }
    };
    let dir = is_dir_fd(&fd).map_err(|e| format!("{}: {e}", b.name))?;
    if dir && !allow_dir {
        return Err(format!("{}: must be a regular file", b.name));
    }
    Ok(Named {
        name: b.name.clone(),
        fd,
        dir,
    })
}

/// Open everything the sandbox will contain. Runs in the sandbox's init,
/// in the new mount namespace, before anything is mounted.
pub fn prepare(cfg: &Config) -> Result<Prepared, String> {
    let mut p = Prepared {
        runtime: Vec::new(),
        etc: Vec::new(),
        inputs: Vec::new(),
        job: Vec::new(),
        devs: Vec::new(),
    };
    for path in &cfg.runtime {
        if !path.is_absolute() || sys::normalize(path) != *path || path == Path::new("/") {
            return Err(format!(
                "runtime path {} must be absolute, normalised and not /",
                path.display()
            ));
        }
        p.runtime.extend(open_entry(path)?);
    }
    for path in &cfg.etc {
        if !path.starts_with("/etc/") {
            return Err(format!("{} is not under /etc", path.display()));
        }
        p.etc.extend(open_entry(path)?);
    }
    for b in &cfg.inputs {
        p.inputs.push(open_bind(b, true)?);
    }
    for b in &cfg.job_files {
        p.job.push(open_bind(b, false)?);
    }
    for (dev, rw) in [
        ("null", true),
        ("zero", false),
        ("urandom", false),
        ("random", false),
    ] {
        let fd = sys::openat2(
            libc::AT_FDCWD,
            &Path::new("/dev").join(dev),
            libc::O_PATH | libc::O_CLOEXEC,
            0,
            0,
        )
        .map_err(|e| format!("/dev/{dev}: {}", std::io::Error::from_raw_os_error(e)))?;
        p.devs.push((dev, fd, rw));
    }
    Ok(p)
}

// ---- inside the new namespaces -------------------------------------------------

fn mount(
    src: Option<&str>,
    target: &Path,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> Result<(), String> {
    let (s, f, d) = (src.map(cstr), fstype.map(cstr), data.map(cstr));
    let t = cpath(target);
    let r = unsafe {
        libc::mount(
            s.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            t.as_ptr(),
            f.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            flags,
            d.as_ref()
                .map_or(std::ptr::null(), |c| c.as_ptr() as *const libc::c_void),
        )
    };
    check(r, format!("mount {}", target.display())).map(|_| ())
}

/// Flags of the mount at `target` that a user namespace may not clear
/// (the kernel "locks" them), so a remount must repeat them.
fn locked_flags(target: &Path) -> libc::c_ulong {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath(target).as_ptr(), &mut st) } != 0 {
        return 0;
    }
    let f = st.f_flag;
    let mut out = 0;
    for (st_bit, ms_bit) in [
        (libc::ST_RDONLY, libc::MS_RDONLY),
        (libc::ST_NOSUID, libc::MS_NOSUID),
        (libc::ST_NODEV, libc::MS_NODEV),
        (libc::ST_NOEXEC, libc::MS_NOEXEC),
        (libc::ST_NOATIME, libc::MS_NOATIME),
        (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        (libc::ST_RELATIME, libc::MS_RELATIME),
    ] {
        if f & st_bit != 0 {
            out |= ms_bit;
        }
    }
    out
}

/// Bind the object behind `fd` onto `target`, then apply `flags` (e.g. read-only).
fn bind_fd(fd: &OwnedFd, target: &Path, flags: libc::c_ulong) -> Result<(), String> {
    let src = format!("/proc/self/fd/{}", fd.as_raw_fd());
    if mount(Some(&src), target, None, libc::MS_BIND, None).is_err() {
        // A tree with mounts below it must be bound recursively in a user namespace.
        mount(Some(&src), target, None, libc::MS_BIND | libc::MS_REC, None)?;
    }
    let keep = locked_flags(target);
    mount(
        None,
        target,
        None,
        libc::MS_BIND | libc::MS_REMOUNT | flags | keep,
        None,
    )
}

fn under(root: &Path, p: &Path) -> PathBuf {
    root.join(p.strip_prefix("/").unwrap_or(p))
}

fn make_target(path: &Path, dir: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let r = if dir {
        fs::create_dir_all(path)
    } else {
        fs::File::create(path).map(|_| ())
    };
    r.map_err(|e| format!("create {}: {e}", path.display()))
}

fn place(root: &Path, e: &Entry, flags: libc::c_ulong) -> Result<(), String> {
    match e {
        Entry::Symlink { path, target } => {
            let at = under(root, path);
            if let Some(parent) = at.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            std::os::unix::fs::symlink(target, &at)
                .map_err(|e| format!("symlink {}: {e}", at.display()))
        }
        Entry::Node { path, fd, dir } => {
            let at = under(root, path);
            make_target(&at, *dir)?;
            bind_fd(fd, &at, flags)
        }
    }
}

fn tmpfs(target: &Path, mb: u64, mode: &str, flags: libc::c_ulong) -> Result<(), String> {
    make_target(target, true)?;
    let opts = format!("size={mb}m,mode={mode},nr_inodes=65536");
    mount(Some("tmpfs"), target, Some("tmpfs"), flags, Some(&opts))
}

fn write(root: &Path, rel: &str, data: &str) -> Result<(), String> {
    let p = root.join(rel);
    fs::write(&p, data).map_err(|e| format!("write {}: {e}", p.display()))
}

/// Assemble the new root and pivot into it. Must run inside fresh user +
/// mount namespaces (and the PID namespace, for /proc). Returns whether
/// /proc was mounted.
pub fn build_root(p: &Prepared, cfg: &Config) -> Result<bool, String> {
    const RO: libc::c_ulong = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV;
    const DATA: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let root = Path::new(STAGING);

    // Nothing we do from here on may propagate back to the host.
    mount(
        None,
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
        None,
    )?;
    mount(
        Some("tmpfs"),
        root,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some("size=16m,mode=0755"),
    )?;

    for e in &p.runtime {
        place(root, e, RO)?;
    }

    make_target(&root.join("etc"), true)?;
    for e in &p.etc {
        place(root, e, RO)?;
    }
    let (u, g) = (SANDBOX_UID, SANDBOX_UID);
    write(
        root,
        "etc/passwd",
        &format!(
            "root:x:0:0:root:/root:/usr/sbin/nologin\nsandbox:x:{u}:{g}:sandbox:/work:/bin/sh\n"
        ),
    )?;
    write(root, "etc/group", &format!("root:x:0:\nsandbox:x:{g}:\n"))?;
    write(root, "etc/hosts", "127.0.0.1 localhost\n::1 localhost\n")?;
    write(root, "etc/hostname", "sandbox\n")?;

    make_target(&root.join("dev"), true)?;
    for (name, fd, rw) in &p.devs {
        let at = root.join("dev").join(name);
        make_target(&at, false)?;
        // No MS_NODEV here: these binds exist to be used as devices.
        let flags = if *rw {
            libc::MS_NOSUID | libc::MS_NOEXEC
        } else {
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NOEXEC
        };
        bind_fd(fd, &at, flags)?;
    }
    tmpfs(&root.join("dev/shm"), cfg.limits.tmp_mb, "1777", DATA)?;

    make_target(&root.join("input"), true)?;
    for n in &p.inputs {
        let at = root.join("input").join(&n.name);
        make_target(&at, n.dir)?;
        bind_fd(&n.fd, &at, RO | libc::MS_NOEXEC)?;
    }
    make_target(&root.join("job"), true)?;
    for n in &p.job {
        let at = root.join("job").join(&n.name);
        make_target(&at, false)?;
        bind_fd(&n.fd, &at, RO | libc::MS_NOEXEC)?;
    }

    tmpfs(&root.join("work"), cfg.limits.work_mb, "0755", DATA)?;
    tmpfs(&root.join("tmp"), cfg.limits.tmp_mb, "1777", DATA)?;
    // Tools that spill to /var/tmp (Polars, sort) share /tmp's space.
    make_target(&root.join("var"), true)?;
    std::os::unix::fs::symlink("/tmp", root.join("var/tmp"))
        .map_err(|e| format!("symlink /var/tmp: {e}"))?;

    make_target(&root.join("proc"), true)?;
    let proc_ok = if cfg.proc_fs {
        mount(Some("proc"), &root.join("proc"), Some("proc"), DATA, None).map_err(|e| {
            format!("{e} (a container needs --security-opt systempaths=unconfined)")
        })?;
        for (l, t) in [
            ("fd", "/proc/self/fd"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
        ] {
            std::os::unix::fs::symlink(t, root.join("dev").join(l))
                .map_err(|e| format!("symlink /dev/{l}: {e}"))?;
        }
        true
    } else {
        false
    };

    // Seal the root read-only, then make it "/" and drop the host's root.
    mount(
        None,
        root,
        None,
        libc::MS_REMOUNT | libc::MS_BIND | RO,
        None,
    )?;
    let dot = cstr(".");
    unsafe {
        check(libc::chdir(cpath(root).as_ptr()), "chdir new root")?;
        if libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) != 0 {
            return Err(last_err("pivot_root"));
        }
        check(
            libc::umount2(dot.as_ptr(), libc::MNT_DETACH),
            "detach old root",
        )?;
        check(libc::chdir(cstr("/").as_ptr()), "chdir /")?;
    }
    Ok(proc_ok)
}

/// Close every fd >= 3 except those in `keep`.
pub fn close_all_except(keep: &[RawFd]) {
    let mut keep: Vec<u32> = keep
        .iter()
        .filter(|&&f| f >= 3)
        .map(|&f| f as u32)
        .collect();
    keep.sort_unstable();
    let mut from = 3u32;
    for k in keep {
        if k > from {
            unsafe { libc::syscall(libc::SYS_close_range, from, k - 1, 0u32) };
        }
        from = k + 1;
    }
    unsafe { libc::syscall(libc::SYS_close_range, from, u32::MAX, 0u32) };
}
