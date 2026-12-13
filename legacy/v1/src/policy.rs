//! Which parts of the host filesystem the sandbox may see, and the
//! race-free helpers the supervisor uses to open things on its behalf.

use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

pub struct Root {
    /// Path as the sandboxed program sees it (lexically normalised).
    pub path: PathBuf,
    /// O_PATH handle opened at startup; all access goes *through* this fd.
    fd: OwnedFd,
    is_dir: bool,
    pub writable: bool,
}

pub struct Policy {
    pub roots: Vec<Root>,
    pub allow_inet: bool,
    pub verbose: bool,
}

/// Lexically normalise an absolute path ("/a/./b/../c" -> "/a/c").
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn cstr(p: &Path) -> Result<CString, i32> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)
}

/// openat2(2) wrapper.
pub fn openat2(dirfd: RawFd, path: &Path, flags: i32, mode: u32, resolve: u64) -> Result<OwnedFd, i32> {
    let c = cstr(path)?;
    let how = OpenHow { flags: flags as u32 as u64, mode: mode as u64, resolve };
    let r = unsafe {
        libc::syscall(libc::SYS_openat2, dirfd, c.as_ptr(), &how as *const OpenHow, std::mem::size_of::<OpenHow>())
    };
    if r < 0 {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) })
    }
}

impl Policy {
    pub fn new(allow_inet: bool, verbose: bool) -> Self {
        Policy { roots: Vec::new(), allow_inet, verbose }
    }

    /// Grant access to a host path. Missing paths are skipped.
    pub fn add_root(&mut self, path: &str, writable: bool) -> std::io::Result<()> {
        let abs = std::path::absolute(path)?;
        let norm = normalize(&abs);
        let meta = match std::fs::metadata(&norm) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let fd = openat2(libc::AT_FDCWD, &norm, libc::O_PATH | libc::O_CLOEXEC, 0, 0)
            .map_err(std::io::Error::from_raw_os_error)?;
        // A later, more specific grant replaces an earlier one for the same path.
        self.roots.retain(|r| r.path != norm);
        self.roots.push(Root { path: norm, fd, is_dir: meta.is_dir(), writable });
        Ok(())
    }

    /// Find the most specific root containing `path`.
    /// Returns the root and the path relative to it.
    pub fn find(&self, path: &Path) -> Option<(&Root, PathBuf)> {
        let mut best: Option<(&Root, PathBuf)> = None;
        for r in &self.roots {
            let rel = if r.is_dir {
                match path.strip_prefix(&r.path) {
                    Ok(rel) => rel.to_path_buf(),
                    Err(_) => continue,
                }
            } else if path == r.path {
                PathBuf::new()
            } else {
                continue;
            };
            let longer = best.as_ref().map_or(true, |(b, _)| r.path.as_os_str().len() > b.path.as_os_str().len());
            if longer {
                best = Some((r, rel));
            }
        }
        best
    }

    /// Open `path` *inside* `root`. RESOLVE_BENEATH makes the kernel refuse any
    /// `..` or symlink that would climb out of the root, so a sandboxed program
    /// can't plant a symlink to /etc/shadow and trick us into opening it.
    pub fn open_in(&self, root: &Root, rel: &Path, flags: i32, mode: u32) -> Result<OwnedFd, i32> {
        if root.is_dir {
            let rel = if rel.as_os_str().is_empty() { Path::new(".") } else { rel };
            openat2(root.fd.as_raw_fd(), rel, flags, mode, RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)
        } else {
            openat2(libc::AT_FDCWD, &root.path, flags, mode, RESOLVE_NO_SYMLINKS)
        }
    }

    /// Open the *parent directory* of `rel` inside `root` and return it with the
    /// final path component — used for mkdir/unlink emulation.
    pub fn open_parent(&self, root: &Root, rel: &Path) -> Result<(OwnedFd, PathBuf), i32> {
        if !root.is_dir {
            return Err(libc::EPERM);
        }
        let name = match rel.file_name() {
            Some(n) => PathBuf::from(n),
            None => return Err(libc::EBUSY), // the root itself
        };
        let parent = rel.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let dfd = openat2(
            root.fd.as_raw_fd(),
            parent,
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
            RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS,
        )?;
        Ok((dfd, name))
    }
}

/// When a path inside a root contains an absolute symlink (e.g.
/// /etc/localtime -> /usr/share/zoneinfo/...), RESOLVE_BENEATH refuses it with
/// EXDEV. We then resolve it ourselves and re-check the *target* against the
/// policy. Even if the link is swapped between here and the open, the final
/// open is still confined beneath whatever root the target matched.
pub fn canonical_fallback(path: &Path) -> Option<PathBuf> {
    if let Ok(c) = std::fs::canonicalize(path) {
        return Some(c);
    }
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    Some(parent.join(path.file_name()?))
}

pub fn path_from_bytes(b: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(b))
}
