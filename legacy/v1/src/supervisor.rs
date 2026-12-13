//! The "Sentry": receives paused syscalls from the kernel and emulates them.
//!
//! Golden rule (same as gVisor): never let the kernel run a security-relevant
//! syscall with arguments that live in the sandbox's memory, because another
//! thread in the sandbox can rewrite them after we've checked them (TOCTOU).
//! Instead we copy the arguments out once, do the work ourselves, and hand the
//! result back - for opens, by injecting a file descriptor into the process.

use crate::policy::{self, Policy};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

// ---- kernel ABI (linux/seccomp.h) -------------------------------------------

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct SeccompData {
    pub nr: i32,
    pub arch: u32,
    pub ip: u64,
    pub args: [u64; 6],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Notif {
    pub id: u64,
    pub pid: u32,
    pub flags: u32,
    pub data: SeccompData,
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

const IOCTL_NOTIF_RECV: u64 = 0xC050_2100; //   _IOWR('!', 0, struct seccomp_notif)
const IOCTL_NOTIF_SEND: u64 = 0xC018_2101; //   _IOWR('!', 1, struct seccomp_notif_resp)
const IOCTL_NOTIF_ID_VALID: u64 = 0x4008_2102; // _IOW('!', 2, __u64)
const IOCTL_NOTIF_ADDFD: u64 = 0x4018_2103; //  _IOW('!', 3, struct seccomp_notif_addfd)
const USER_NOTIF_FLAG_CONTINUE: u32 = 1;
const ADDFD_FLAG_SEND: u32 = 2;

const _: () = assert!(std::mem::size_of::<Notif>() == 80);
const _: () = assert!(std::mem::size_of::<NotifResp>() == 24);
const _: () = assert!(std::mem::size_of::<NotifAddfd>() == 24);

// ---- outcomes ----------------------------------------------------------------

enum Outcome {
    Errno(i32),
    Value(i64),
    /// Let the real kernel run it. Only used for execve, which can't be emulated.
    Continue,
    /// Install this fd in the sandboxed process and return its number.
    AddFd(OwnedFd, bool),
    /// A worker thread will answer later (blocking connect()).
    Deferred,
}

pub struct Supervisor {
    listener: RawFd,
    policy: Policy,
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

fn ename(e: i32) -> String {
    let s = std::io::Error::from_raw_os_error(e).to_string();
    s.split(" (os error").next().unwrap_or(&s).to_string()
}

fn send_resp(listener: RawFd, resp: &NotifResp) {
    // ENOENT just means the process died while we were thinking.
    unsafe { libc::ioctl(listener, IOCTL_NOTIF_SEND as _, resp as *const NotifResp) };
}

impl Supervisor {
    pub fn new(listener: RawFd, policy: Policy) -> Self {
        Supervisor { listener, policy }
    }

    /// Main loop. Returns when every sandboxed process has exited.
    pub fn run(&self, child: libc::pid_t) -> i32 {
        let mut exit_code = 0;
        loop {
            let mut pfd = libc::pollfd { fd: self.listener, events: libc::POLLIN, revents: 0 };
            let n = unsafe { libc::poll(&mut pfd, 1, 100) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                self.handle_one();
            }
            // Reap children (we're a subreaper, so orphans come to us too).
            loop {
                let mut st = 0;
                let pid = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
                if pid > 0 {
                    if pid == child {
                        exit_code = if libc::WIFEXITED(st) {
                            libc::WEXITSTATUS(st)
                        } else {
                            128 + libc::WTERMSIG(st)
                        };
                    }
                    continue;
                }
                if pid < 0 && errno() == libc::ECHILD {
                    return exit_code;
                }
                break;
            }
            if n > 0 && pfd.revents & libc::POLLHUP != 0 && pfd.revents & libc::POLLIN == 0 {
                // No process uses the filter any more; just wait for the reaping above.
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    fn handle_one(&self) {
        let mut n = Notif::default();
        if unsafe { libc::ioctl(self.listener, IOCTL_NOTIF_RECV as _, &mut n as *mut Notif) } != 0 {
            return; // EINTR / ENOENT (target died)
        }
        let outcome = self.dispatch(&n);
        let mut resp = NotifResp { id: n.id, ..Default::default() };
        match outcome {
            Outcome::Deferred => return,
            Outcome::Errno(e) => resp.error = -e,
            Outcome::Value(v) => resp.val = v,
            Outcome::Continue => resp.flags = USER_NOTIF_FLAG_CONTINUE,
            Outcome::AddFd(fd, cloexec) => {
                let add = NotifAddfd {
                    id: n.id,
                    flags: ADDFD_FLAG_SEND, // install + reply atomically
                    srcfd: fd.as_raw_fd() as u32,
                    newfd: 0,
                    newfd_flags: if cloexec { libc::O_CLOEXEC as u32 } else { 0 },
                };
                let r = unsafe { libc::ioctl(self.listener, IOCTL_NOTIF_ADDFD as _, &add as *const NotifAddfd) };
                if r >= 0 {
                    return; // already answered by the kernel
                }
                resp.error = -errno();
            }
        }
        send_resp(self.listener, &resp);
    }

    fn id_valid(&self, id: u64) -> bool {
        unsafe { libc::ioctl(self.listener, IOCTL_NOTIF_ID_VALID as _, &id as *const u64) == 0 }
    }

    fn log(&self, pid: u32, what: &str, path: &Path, denied: Option<i32>) {
        match denied {
            Some(e) => eprintln!("[minibox] DENY  pid {pid} {what} {} -> {}", path.display(), ename(e)),
            None if self.policy.verbose => eprintln!("[minibox] allow pid {pid} {what} {}", path.display()),
            None => {}
        }
    }

    fn dispatch(&self, n: &Notif) -> Outcome {
        let a = n.data.args;
        let nr = n.data.nr as i64;
        use libc::*;
        let r: Result<Outcome, i32> = match nr {
            x if x == SYS_openat => self.sys_open(n, a[0] as i32, a[1], a[2] as i32, a[3] as u32),
            x if x == SYS_mkdirat => self.sys_mkdir(n, a[0] as i32, a[1], a[2] as u32),
            x if x == SYS_unlinkat => self.sys_unlink(n, a[0] as i32, a[1], a[2] as i32),
            x if x == SYS_execve => self.sys_exec(n, AT_FDCWD, a[0]),
            x if x == SYS_execveat => self.sys_exec(n, a[0] as i32, a[1]),
            x if x == SYS_connect => self.sys_connect(n, a[0] as i32, a[1], a[2] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_open => self.sys_open(n, AT_FDCWD, a[0], a[1] as i32, a[2] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_creat => self.sys_open(n, AT_FDCWD, a[0], O_CREAT | O_WRONLY | O_TRUNC, a[1] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_mkdir => self.sys_mkdir(n, AT_FDCWD, a[0], a[1] as u32),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_unlink => self.sys_unlink(n, AT_FDCWD, a[0], 0),
            #[cfg(target_arch = "x86_64")]
            x if x == SYS_rmdir => self.sys_unlink(n, AT_FDCWD, a[0], AT_REMOVEDIR),
            _ => Err(ENOSYS),
        };
        r.unwrap_or_else(Outcome::Errno)
    }

    // ---- reading the sandbox's memory --------------------------------------

    /// Open /proc/<pid>/mem and *then* confirm the notification is still live,
    /// so we know the fd belongs to the right process (not a recycled pid).
    fn open_mem(&self, n: &Notif) -> Result<File, i32> {
        let f = File::open(format!("/proc/{}/mem", n.pid)).map_err(|_| libc::ESRCH)?;
        if !self.id_valid(n.id) {
            return Err(libc::ESRCH);
        }
        Ok(f)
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

    /// Copy a path argument out of the sandbox and make it absolute + normalised.
    fn read_path(&self, n: &Notif, dirfd: i32, addr: u64) -> Result<PathBuf, i32> {
        let mem = self.open_mem(n)?;
        let raw = Self::read_cstr(&mem, addr)?;
        if raw.is_empty() {
            return Err(libc::ENOENT);
        }
        let p = policy::path_from_bytes(&raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            let link = if dirfd == libc::AT_FDCWD {
                format!("/proc/{}/cwd", n.pid)
            } else {
                format!("/proc/{}/fd/{}", n.pid, dirfd)
            };
            let base = std::fs::read_link(link).map_err(|_| libc::EBADF)?;
            if !base.is_absolute() {
                return Err(libc::ENOTDIR); // e.g. "pipe:[123]"
            }
            base.join(p)
        };
        let mut norm = policy::normalize(&full);
        // "/proc/self" must mean the sandboxed process, not us.
        if let Ok(rest) = norm.strip_prefix("/proc/self") {
            norm = PathBuf::from(format!("/proc/{}", n.pid)).join(rest);
        }
        Ok(norm)
    }

    fn umask_of(pid: u32) -> u32 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("Umask:"))
                    .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
            })
            .unwrap_or(0o022)
    }

    // ---- open / openat / creat ----------------------------------------------

    fn sys_open(&self, n: &Notif, dir: i32, addr: u64, flags: i32, mode: u32) -> Result<Outcome, i32> {
        use libc::*;
        let path = self.read_path(n, dir, addr)?;
        let creating = flags & O_CREAT != 0 || flags & O_TMPFILE == O_TMPFILE;
        let wants_write = flags & O_ACCMODE != O_RDONLY || flags & O_TRUNC != 0 || creating;
        let what = if wants_write { "open(w)" } else { "open(r)" };

        const VALID: i32 = O_ACCMODE | O_CREAT | O_EXCL | O_NOCTTY | O_TRUNC | O_APPEND | O_NONBLOCK | O_DSYNC
            | O_ASYNC | O_DIRECT | O_LARGEFILE | O_DIRECTORY | O_NOFOLLOW | O_NOATIME | O_SYNC | O_PATH | O_TMPFILE;
        let guest_nonblock = flags & O_NONBLOCK != 0;
        // We open on the guest's behalf: always O_CLOEXEC + O_NOCTTY for *our* copy,
        // and O_NONBLOCK so a FIFO can't wedge the supervisor.
        let our_flags = (flags & VALID & !O_CLOEXEC) | O_CLOEXEC | O_NOCTTY | O_NONBLOCK;
        let mode = if creating { mode & 0o7777 & !Self::umask_of(n.pid) } else { 0 };

        let attempt = |p: &Path| -> Result<OwnedFd, i32> {
            let (root, rel) = self.policy.find(p).ok_or(EACCES)?;
            if wants_write && !root.writable {
                return Err(EACCES);
            }
            self.policy.open_in(root, &rel, our_flags, mode)
        };

        let result = match attempt(&path) {
            Err(EXDEV) => match policy::canonical_fallback(&path) {
                Some(c) => attempt(&c).map_err(|e| if e == EXDEV { EACCES } else { e }),
                None => Err(EACCES),
            },
            r => r,
        };

        match result {
            Ok(fd) => {
                if !guest_nonblock && flags & O_PATH == 0 {
                    unsafe {
                        let fl = fcntl(fd.as_raw_fd(), F_GETFL);
                        fcntl(fd.as_raw_fd(), F_SETFL, fl & !O_NONBLOCK);
                    }
                }
                self.log(n.pid, what, &path, None);
                Ok(Outcome::AddFd(fd, flags & O_CLOEXEC != 0))
            }
            Err(e) => {
                if e == EACCES || e == EXDEV || e == ELOOP {
                    self.log(n.pid, what, &path, Some(e));
                }
                Err(e)
            }
        }
    }

    // ---- mkdir / unlink / rmdir ---------------------------------------------

    fn writable_parent(&self, path: &Path) -> Result<(OwnedFd, PathBuf), i32> {
        let (root, rel) = self.policy.find(path).ok_or(libc::EACCES)?;
        if !root.writable {
            return Err(libc::EACCES);
        }
        self.policy.open_parent(root, &rel)
    }

    fn sys_mkdir(&self, n: &Notif, dirfd: i32, addr: u64, mode: u32) -> Result<Outcome, i32> {
        let path = self.read_path(n, dirfd, addr)?;
        let (dfd, name) = self.writable_parent(&path).inspect_err(|&e| self.log(n.pid, "mkdir", &path, Some(e)))?;
        let c = std::ffi::CString::new(name.as_os_str().as_encoded_bytes()).map_err(|_| libc::EINVAL)?;
        let mode = mode & 0o7777 & !Self::umask_of(n.pid);
        if unsafe { libc::mkdirat(dfd.as_raw_fd(), c.as_ptr(), mode) } != 0 {
            return Err(errno());
        }
        self.log(n.pid, "mkdir", &path, None);
        Ok(Outcome::Value(0))
    }

    fn sys_unlink(&self, n: &Notif, dirfd: i32, addr: u64, flags: i32) -> Result<Outcome, i32> {
        let path = self.read_path(n, dirfd, addr)?;
        let what = if flags & libc::AT_REMOVEDIR != 0 { "rmdir" } else { "unlink" };
        let (dfd, name) = self.writable_parent(&path).inspect_err(|&e| self.log(n.pid, what, &path, Some(e)))?;
        let c = std::ffi::CString::new(name.as_os_str().as_encoded_bytes()).map_err(|_| libc::EINVAL)?;
        if unsafe { libc::unlinkat(dfd.as_raw_fd(), c.as_ptr(), flags & libc::AT_REMOVEDIR) } != 0 {
            return Err(errno());
        }
        self.log(n.pid, what, &path, None);
        Ok(Outcome::Value(0))
    }

    // ---- execve: observed, not emulated --------------------------------------

    fn sys_exec(&self, n: &Notif, dirfd: i32, addr: u64) -> Result<Outcome, i32> {
        // execve can't be emulated from outside, so we let it through and log it.
        // Not a security boundary: the binary still only gets the file access
        // the policy allows once it's running.
        if self.policy.verbose {
            if let Ok(p) = self.read_path(n, dirfd, addr) {
                self.log(n.pid, "exec", &p, None);
            }
        }
        Ok(Outcome::Continue)
    }

    // ---- connect --------------------------------------------------------------

    fn sys_connect(&self, n: &Notif, sockfd: i32, addr: u64, len: u32) -> Result<Outcome, i32> {
        use libc::*;
        let len = (len as usize).min(std::mem::size_of::<sockaddr_storage>());
        if len < 2 {
            return Err(EINVAL);
        }
        let mem = self.open_mem(n)?;
        let mut sa = vec![0u8; len];
        mem.read_exact_at(&mut sa, addr).map_err(|_| EFAULT)?;
        let family = u16::from_ne_bytes([sa[0], sa[1]]) as i32;
        let label = Path::new(match family {
            AF_UNIX => "unix-socket",
            AF_INET => "inet",
            AF_INET6 => "inet6",
            _ => "socket",
        });

        if family == AF_UNIX {
            // Host UNIX sockets (docker.sock, dbus, ...) are a classic escape.
            self.log(n.pid, "connect", label, Some(EACCES));
            return Err(EACCES);
        }
        if !self.policy.allow_inet || !matches!(family, AF_INET | AF_INET6 | AF_UNSPEC) {
            self.log(n.pid, "connect", label, Some(EACCES));
            return Err(EACCES);
        }

        // Grab the guest's socket itself (same open file, shared state) so we
        // connect exactly the socket we inspected, with the address we copied.
        let tgid = std::fs::read_to_string(format!("/proc/{}/status", n.pid))
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Tgid:")).and_then(|v| v.trim().parse::<i32>().ok()))
            .ok_or(ESRCH)?;
        let pidfd = unsafe { syscall(SYS_pidfd_open, tgid, 0) };
        if pidfd < 0 {
            return Err(ESRCH);
        }
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd as RawFd) };
        if !self.id_valid(n.id) {
            return Err(ESRCH);
        }
        let sock = unsafe { syscall(SYS_pidfd_getfd, pidfd.as_raw_fd(), sockfd, 0) };
        if sock < 0 {
            return Err(EBADF);
        }
        let sock = unsafe { OwnedFd::from_raw_fd(sock as RawFd) };
        let mut domain: c_int = 0;
        let mut dl = std::mem::size_of::<c_int>() as socklen_t;
        unsafe { getsockopt(sock.as_raw_fd(), SOL_SOCKET, SO_DOMAIN, &mut domain as *mut _ as *mut c_void, &mut dl) };
        if domain != AF_INET && domain != AF_INET6 {
            self.log(n.pid, "connect", label, Some(EACCES));
            return Err(EACCES);
        }

        // connect() can block for seconds; do it on a worker thread so other
        // syscalls keep flowing.
        if self.policy.verbose {
            self.log(n.pid, "connect", label, None);
        }
        let listener = self.listener;
        let id = n.id;
        std::thread::spawn(move || {
            let r = unsafe { connect(sock.as_raw_fd(), sa.as_ptr() as *const sockaddr, sa.len() as socklen_t) };
            let mut resp = NotifResp { id, ..Default::default() };
            if r != 0 {
                resp.error = -errno();
            }
            send_resp(listener, &resp);
        });
        Ok(Outcome::Deferred)
    }
}
