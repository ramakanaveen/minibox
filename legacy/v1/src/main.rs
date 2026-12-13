//! minibox - a tiny gVisor-style sandbox.
//!
//!   minibox [-v] [--ro PATH]... [--rw PATH]... [--net] [--no-defaults] -- CMD [ARGS...]
//!
//! The child installs a seccomp filter that routes file and network syscalls
//! to us (the supervisor) through a seccomp user-notification fd. We emulate
//! those calls against a whitelist of host paths, so the sandboxed program can
//! only touch what it's been given.

mod filter;
mod policy;
mod supervisor;

use std::ffi::CString;
use std::os::fd::RawFd;

const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: libc::c_ulong = 1 << 3;

const DEFAULT_RO: &[&str] = &[
    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc",
    "/dev/zero", "/dev/urandom", "/dev/random",
];
const DEFAULT_RW: &[&str] = &["/dev/null"];

fn usage() -> ! {
    eprintln!(
        "usage: minibox [-v] [--ro PATH]... [--rw PATH]... [--net] [--no-defaults] -- CMD [ARGS...]\n\n\
         \x20 --ro PATH      allow reading PATH (file or directory tree)\n\
         \x20 --rw PATH      allow reading and writing PATH\n\
         \x20 --net          allow outbound TCP/UDP (IPv4/IPv6)\n\
         \x20 --no-defaults  don't grant read access to /usr, /lib, /etc, ...\n\
         \x20 -v             log every emulated syscall, not just denials"
    );
    std::process::exit(2)
}

fn die(msg: &str) -> ! {
    eprintln!("minibox: {msg}: {}", std::io::Error::last_os_error());
    std::process::exit(125)
}

/// Pass a file descriptor over a UNIX socket (SCM_RIGHTS).
unsafe fn send_fd(sock: RawFd, fd: RawFd) -> bool {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr() as *mut _, iov_len: 1 };
    let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
    let mut cbuf = [0u8; 64];
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut _;
    msg.msg_controllen = space as _;
    let c = libc::CMSG_FIRSTHDR(&msg);
    (*c).cmsg_level = libc::SOL_SOCKET;
    (*c).cmsg_type = libc::SCM_RIGHTS;
    (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
    std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut RawFd, fd);
    libc::sendmsg(sock, &msg, 0) == 1
}

unsafe fn recv_fd(sock: RawFd) -> Option<RawFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr() as *mut _, iov_len: 1 };
    let mut cbuf = [0u8; 64];
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut _;
    msg.msg_controllen = cbuf.len() as _;
    if libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) != 1 {
        return None;
    }
    let c = libc::CMSG_FIRSTHDR(&msg);
    if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
        return None;
    }
    Some(std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const RawFd))
}

fn main() {
    // ---- arguments ----
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut ro, mut rw) = (Vec::new(), Vec::new());
    let (mut net, mut verbose, mut defaults) = (false, false, true);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ro" => { i += 1; ro.push(args.get(i).cloned().unwrap_or_else(|| usage())); }
            "--rw" => { i += 1; rw.push(args.get(i).cloned().unwrap_or_else(|| usage())); }
            "--net" => net = true,
            "--no-defaults" => defaults = false,
            "-v" | "--verbose" => verbose = true,
            "--" => { i += 1; break; }
            "-h" | "--help" => usage(),
            s if s.starts_with('-') => usage(),
            _ => break,
        }
        i += 1;
    }
    let cmd = &args[i..];
    if cmd.is_empty() {
        usage();
    }

    // ---- policy ----
    let mut pol = policy::Policy::new(net, verbose);
    if defaults {
        for p in DEFAULT_RO { pol.add_root(p, false).ok(); }
        for p in DEFAULT_RW { pol.add_root(p, true).ok(); }
    }
    for p in &ro {
        pol.add_root(p, false).unwrap_or_else(|e| { eprintln!("minibox: --ro {p}: {e}"); std::process::exit(2) });
    }
    for p in &rw {
        pol.add_root(p, true).unwrap_or_else(|e| { eprintln!("minibox: --rw {p}: {e}"); std::process::exit(2) });
    }

    // Prepare everything the child needs *before* fork: no allocation after.
    let prog_insns = filter::build(net);
    let prog = libc::sock_fprog { len: prog_insns.len() as u16, filter: prog_insns.as_ptr() as *mut _ };
    let c_args: Vec<CString> = cmd.iter().map(|a| CString::new(a.as_bytes()).unwrap()).collect();
    let mut argv: Vec<*const libc::c_char> = c_args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());

    unsafe {
        // Orphaned grandchildren get re-parented to us, so we can reap them.
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);

        let mut sv = [0 as RawFd; 2];
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) != 0 {
            die("socketpair");
        }

        let pid = libc::fork();
        if pid < 0 {
            die("fork");
        }

        if pid == 0 {
            // ---------------- child ----------------
            libc::close(sv[0]);
            let fail = |m: &[u8]| -> ! {
                libc::write(2, m.as_ptr() as *const _, m.len());
                libc::_exit(126)
            };
            // Required to install a filter without CAP_SYS_ADMIN; also stops
            // setuid binaries gaining privileges inside the sandbox.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                fail(b"minibox: PR_SET_NO_NEW_PRIVS failed\n");
            }
            let lfd = libc::syscall(
                libc::SYS_seccomp,
                SECCOMP_SET_MODE_FILTER,
                SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &prog as *const libc::sock_fprog,
            );
            if lfd < 0 {
                fail(b"minibox: installing seccomp filter failed (kernel >= 5.14 needed)\n");
            }
            // Hand the listener to the supervisor, then drop our copy so the
            // sandboxed program can never answer its own notifications.
            if !send_fd(sv[1], lfd as RawFd) {
                fail(b"minibox: could not pass listener fd\n");
            }
            libc::close(lfd as RawFd);
            libc::close(sv[1]);
            libc::execvp(argv[0], argv.as_ptr());
            fail(b"minibox: exec failed\n");
        }

        // ---------------- supervisor ----------------
        libc::close(sv[1]);
        // Ctrl-C goes to the sandboxed program; we exit when it does.
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);

        let listener = match recv_fd(sv[0]) {
            Some(fd) => fd,
            None => {
                let mut st = 0;
                libc::waitpid(pid, &mut st, 0);
                std::process::exit(if libc::WIFEXITED(st) { libc::WEXITSTATUS(st) } else { 125 });
            }
        };
        libc::close(sv[0]);

        let sup = supervisor::Supervisor::new(listener, pol);
        let code = sup.run(pid);
        std::process::exit(code);
    }
}
