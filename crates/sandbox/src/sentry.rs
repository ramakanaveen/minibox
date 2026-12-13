//! The Sentry: the supervisor side of the seccomp layer. The kernel pauses
//! each file open the job makes and hands it here; we check it against the
//! policy and **do the open ourselves**, then inject the fd into the job.
//!
//! Like gVisor, we never let the kernel re-run a checked call with arguments
//! that live in the job's memory (another thread could rewrite them after the
//! check). We copy the path once, resolve it with `RESOLVE_IN_ROOT` against the
//! job's own root, and act on our copy.

use crate::seccomp::table;
use crate::sys::{self, errno};
use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

// ---- kernel ABI (linux/seccomp.h) -------------------------------------------

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SeccompData {
    nr: i32,
    arch: u32,
    ip: u64,
    args: [u64; 6],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Notif {
    id: u64,
    pid: u32,
    flags: u32,
    data: SeccompData,
}

#[repr(C)]
#[derive(Default)]
struct NotifResp {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

#[repr(C)]
struct NotifAddfd {
    id: u64,
    flags: u32,
    srcfd: u32,
    newfd: u32,
    newfd_flags: u32,
}

const IOCTL_NOTIF_RECV: u64 = 0xC050_2100;
const IOCTL_NOTIF_SEND: u64 = 0xC018_2101;
const IOCTL_NOTIF_ID_VALID: u64 = 0x4008_2102;
const IOCTL_NOTIF_ADDFD: u64 = 0x4018_2103;
const USER_NOTIF_FLAG_CONTINUE: u32 = 1;
const ADDFD_FLAG_SEND: u32 = 2;

const _: () = assert!(std::mem::size_of::<Notif>() == 80);
const _: () = assert!(std::mem::size_of::<NotifResp>() == 24);
const _: () = assert!(std::mem::size_of::<NotifAddfd>() == 24);

/// Where the job may create or write files (everything else is read-only).
pub const WRITABLE_DIRS: &[&str] = &["/work", "/tmp", "/dev/shm"];
pub const WRITABLE_FILES: &[&str] = &["/dev/null"];
const MAX_DENIALS: usize = 50;

enum Outcome {
    Errno(i32),
    Continue,
    AddFd(OwnedFd, bool),
}

pub struct Sentry {
    listener: OwnedFd,
    verbose: bool,
    learn: bool,
    learned: HashSet<i64>,
    /// st_dev of /work, /tmp and /dev/shm in the job's root (looked up once).
    writable_devs: Option<Vec<u64>>,
    pub denials: Vec<String>,
}

impl Sentry {
    pub fn new(listener: OwnedFd, verbose: bool, learn: bool) -> Sentry {
        Sentry {
            listener,
            verbose,
            learn,
            learned: HashSet::new(),
            writable_devs: None,
            denials: Vec::new(),
        }
    }

    pub fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Receive and answer one paused syscall.
    pub fn handle_one(&mut self) {
        let mut n = Notif::default();
        if unsafe { libc::ioctl(self.fd(), IOCTL_NOTIF_RECV as _, &mut n as *mut Notif) } != 0 {
            return; // EINTR, or the process died meanwhile
        }
        let outcome = self.dispatch(&n);
        let mut resp = NotifResp {
            id: n.id,
            ..Default::default()
        };
        match outcome {
            Outcome::Errno(e) => resp.error = -e,
            Outcome::Continue => resp.flags = USER_NOTIF_FLAG_CONTINUE,
            Outcome::AddFd(fd, cloexec) => {
                let add = NotifAddfd {
                    id: n.id,
                    flags: ADDFD_FLAG_SEND, // install the fd and answer, atomically
                    srcfd: fd.as_raw_fd() as u32,
                    newfd: 0,
                    newfd_flags: if cloexec { libc::O_CLOEXEC as u32 } else { 0 },
                };
                if unsafe {
                    libc::ioctl(self.fd(), IOCTL_NOTIF_ADDFD as _, &add as *const NotifAddfd)
                } >= 0
                {
                    return;
                }
                resp.error = -errno();
            }
        }
        unsafe { libc::ioctl(self.fd(), IOCTL_NOTIF_SEND as _, &resp as *const NotifResp) };
    }

    fn dispatch(&mut self, n: &Notif) -> Outcome {
        let a = n.data.args;
        let nr = n.data.nr as i64;
        use libc::*;
        let r = match nr {
            x if x == SYS_openat => self.sys_open(n, a[0] as i32, a[1], a[2] as i32, a[3] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_open => self.sys_open(n, AT_FDCWD, a[0], a[1] as i32, a[2] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_creat => {
                self.sys_open(n, AT_FDCWD, a[0], O_CREAT | O_WRONLY | O_TRUNC, a[1] as u32)
            }
            _ if self.learn => {
                if self.learned.insert(nr) {
                    eprintln!(
                        "[minibox] learn: {} (nr {nr}) is not in the allow-list",
                        table::name_of(nr)
                    );
                }
                Ok(Outcome::Continue)
            }
            _ => Err(ENOSYS),
        };
        r.unwrap_or_else(Outcome::Errno)
    }

    fn id_valid(&self, id: u64) -> bool {
        unsafe { libc::ioctl(self.fd(), IOCTL_NOTIF_ID_VALID as _, &id as *const u64) == 0 }
    }

    fn deny(&mut self, pid: u32, what: &str, path: &Path, e: i32) {
        let msg = format!("{what} {} -> {}", path.display(), ename(e));
        if self.verbose {
            eprintln!("[minibox] DENY pid {pid} {msg}");
        }
        if self.denials.len() < MAX_DENIALS && !self.denials.contains(&msg) {
            self.denials.push(msg);
        }
    }

    // ---- reading the job's memory -------------------------------------------

    /// Open /proc/<pid>/<what> and *then* confirm the notification is still
    /// live, so the handle can't belong to a recycled pid.
    fn proc_open(&self, n: &Notif, what: &str, flags: i32) -> Result<OwnedFd, i32> {
        let p = PathBuf::from(format!("/proc/{}/{what}", n.pid));
        let fd = sys::openat2(libc::AT_FDCWD, &p, flags | libc::O_CLOEXEC, 0, 0)
            .map_err(|_| libc::ESRCH)?;
        if !self.id_valid(n.id) {
            return Err(libc::ESRCH);
        }
        Ok(fd)
    }

    fn read_cstr(mem: &File, mut addr: u64) -> Result<Vec<u8>, i32> {
        let mut out = Vec::new();
        while out.len() < 4096 {
            let to_page = 4096 - (addr as usize % 4096);
            let mut buf = vec![0u8; to_page.min(4096 - out.len())];
            let got = mem.read_at(&mut buf, addr).map_err(|_| libc::EFAULT)?;
            if got == 0 {
                return Err(libc::EFAULT);
            }
            if let Some(i) = buf[..got].iter().position(|&b| b == 0) {
                out.extend_from_slice(&buf[..i]);
                return Ok(out);
            }
            out.extend_from_slice(&buf[..got]);
            addr += got as u64;
        }
        Err(libc::ENAMETOOLONG)
    }

    /// The path argument as the job sees it: absolute and normalised.
    fn read_path(&self, n: &Notif, dirfd: i32, addr: u64) -> Result<PathBuf, i32> {
        let mem = File::from(self.proc_open(n, "mem", libc::O_RDONLY)?);
        let raw = Self::read_cstr(&mem, addr)?;
        if raw.is_empty() {
            return Err(libc::ENOENT);
        }
        let p = sys::path_from_bytes(&raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            // The kernel prints these links relative to the job's own root.
            let link = if dirfd == libc::AT_FDCWD {
                format!("/proc/{}/cwd", n.pid)
            } else {
                format!("/proc/{}/fd/{dirfd}", n.pid)
            };
            let base = std::fs::read_link(link).map_err(|_| libc::EBADF)?;
            if !base.is_absolute() {
                return Err(libc::ENOTDIR); // e.g. "pipe:[123]"
            }
            if base.as_os_str().as_encoded_bytes().ends_with(b" (deleted)") {
                return Err(libc::ENOENT);
            }
            base.join(p)
        };
        let mut norm = sys::normalize(&full);
        // "/proc/self" must name the job, not us.
        for prefix in ["/proc/self", "/proc/thread-self"] {
            if let Ok(rest) = norm.strip_prefix(prefix) {
                let nspid = ns_pid(n.pid).ok_or(libc::ESRCH)?;
                norm = PathBuf::from(format!("/proc/{nspid}")).join(rest);
                break;
            }
        }
        Ok(norm)
    }

    // ---- open / openat / creat ------------------------------------------------

    fn sys_open(
        &mut self,
        n: &Notif,
        dir_fd: i32,
        addr: u64,
        flags: i32,
        mode: u32,
    ) -> Result<Outcome, i32> {
        use libc::*;
        let path = self.read_path(n, dir_fd, addr)?;
        let creating = flags & O_CREAT != 0 || flags & O_TMPFILE == O_TMPFILE;
        let wants_write = flags & O_ACCMODE != O_RDONLY || flags & O_TRUNC != 0 || creating;
        let what = if wants_write { "open(w)" } else { "open(r)" };

        // /proc is the only writable filesystem that isn't the job's own scratch space.
        if wants_write && path.starts_with("/proc") {
            self.deny(n.pid, what, &path, EACCES);
            return Err(EACCES);
        }

        const VALID: i32 = O_ACCMODE
            | O_CREAT
            | O_EXCL
            | O_NOCTTY
            | O_TRUNC
            | O_APPEND
            | O_NONBLOCK
            | O_DSYNC
            | O_ASYNC
            | O_DIRECT
            | O_LARGEFILE
            | O_DIRECTORY
            | O_NOFOLLOW
            | O_NOATIME
            | O_SYNC
            | O_PATH
            | O_TMPFILE;
        // Our copy is always close-on-exec and non-blocking, so a FIFO with no
        // peer can't wedge the supervisor; the job's flags are restored below.
        let our_flags = (flags & VALID & !O_CLOEXEC) | O_CLOEXEC | O_NOCTTY | O_NONBLOCK;
        let mode = if creating {
            mode & 0o7777 & !umask_of(n.pid)
        } else {
            0
        };

        let root = self.proc_open(n, "root", O_PATH | O_DIRECTORY)?;
        let rel = path.strip_prefix("/").unwrap_or(&path);
        let rel = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel
        };
        match sys::openat2(
            root.as_raw_fd(),
            rel,
            our_flags,
            mode,
            sys::RESOLVE_IN_ROOT | sys::RESOLVE_NO_MAGICLINKS,
        ) {
            Ok(fd) => {
                // Check where the open *actually* landed (after symlinks), not
                // what the path looked like: writes must hit the job's own tmpfs
                // mounts or /dev/null. Anything else is read-only by mount flags
                // too; this is the second, independent check.
                if wants_write && !self.lands_on_writable(&root, &fd) {
                    self.deny(n.pid, what, &path, EACCES);
                    return Err(EACCES);
                }
                if flags & O_NONBLOCK == 0 && flags & O_PATH == 0 {
                    unsafe {
                        let fl = fcntl(fd.as_raw_fd(), F_GETFL);
                        fcntl(fd.as_raw_fd(), F_SETFL, fl & !O_NONBLOCK);
                    }
                }
                if self.verbose {
                    eprintln!("[minibox] allow pid {} {what} {}", n.pid, path.display());
                }
                Ok(Outcome::AddFd(fd, flags & O_CLOEXEC != 0))
            }
            Err(e) => {
                if matches!(e, EACCES | EPERM | EROFS | ELOOP | EXDEV) {
                    self.deny(n.pid, what, &path, e);
                }
                Err(e)
            }
        }
    }
}

impl Sentry {
    fn lands_on_writable(&mut self, root: &OwnedFd, fd: &OwnedFd) -> bool {
        if self.writable_devs.is_none() {
            let mut devs = Vec::new();
            for d in WRITABLE_DIRS {
                let rel = Path::new(d.trim_start_matches('/'));
                let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
                if let Ok(dfd) = sys::openat2(
                    root.as_raw_fd(),
                    rel,
                    flags,
                    0,
                    sys::RESOLVE_IN_ROOT | sys::RESOLVE_NO_SYMLINKS,
                ) {
                    if let Some(st) = fstat(&dfd) {
                        devs.push(st.st_dev);
                    }
                }
            }
            self.writable_devs = Some(devs);
        }
        match fstat(fd) {
            Some(st) => write_target_ok(
                st.st_mode,
                st.st_dev,
                st.st_rdev,
                self.writable_devs.as_deref().unwrap_or(&[]),
            ),
            None => false,
        }
    }
}

fn fstat(fd: &OwnedFd) -> Option<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } == 0).then_some(st)
}

/// A write is allowed if the opened object is /dev/null, or lives on one of
/// the job's writable tmpfs mounts.
pub fn write_target_ok(mode: u32, dev: u64, rdev: u64, writable_devs: &[u64]) -> bool {
    if mode & libc::S_IFMT == libc::S_IFCHR {
        return rdev == libc::makedev(1, 3); // /dev/null
    }
    writable_devs.contains(&dev)
}

fn ename(e: i32) -> String {
    let s = std::io::Error::from_raw_os_error(e).to_string();
    s.split(" (os error").next().unwrap_or(&s).to_string()
}

fn status_field(pid: u32, key: &str) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
}

fn umask_of(pid: u32) -> u32 {
    status_field(pid, "Umask:")
        .and_then(|v| u32::from_str_radix(&v, 8).ok())
        .unwrap_or(0o022)
}

/// The pid as seen inside the job's own PID namespace (last NSpid entry).
fn ns_pid(pid: u32) -> Option<u32> {
    status_field(pid, "NSpid:")?
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_policy() {
        let devs = [41, 42];
        assert!(write_target_ok(libc::S_IFREG | 0o644, 41, 0, &devs));
        assert!(write_target_ok(libc::S_IFDIR | 0o755, 42, 0, &devs));
        assert!(
            !write_target_ok(libc::S_IFREG | 0o644, 7, 0, &devs),
            "file on a read-only bind"
        );
        assert!(
            write_target_ok(libc::S_IFCHR | 0o666, 5, libc::makedev(1, 3), &devs),
            "/dev/null"
        );
        assert!(
            !write_target_ok(libc::S_IFCHR | 0o666, 41, libc::makedev(1, 5), &devs),
            "/dev/zero, even on a writable dev"
        );
    }
}
