//! Assembles the classic-BPF program the kernel runs on every system call
//! the job makes, and installs it.

use super::table::{self, Table};
use crate::sys::last_err;
use libc::sock_filter;
use std::os::fd::{FromRawFd, OwnedFd};

const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; //    BPF_JMP | BPF_JEQ | BPF_K
const JSET_K: u16 = 0x45; //   BPF_JMP | BPF_JSET | BPF_K
#[cfg(target_arch = "x86_64")]
const JGE_K: u16 = 0x35; //    BPF_JMP | BPF_JGE | BPF_K
const RET_K: u16 = 0x06; //    BPF_RET | BPF_K

pub const RET_ALLOW: u32 = 0x7fff_0000;
pub const RET_USER_NOTIF: u32 = 0x7fc0_0000;
pub const RET_ERRNO: u32 = 0x0005_0000;
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;

const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LO: u32 = 16; // little-endian low 32 bits of args[0]
const OFF_ARG1_LO: u32 = 24;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

/// clone() flags that would create namespaces (incl. CLONE_NEWTIME).
pub const CLONE_NS_FLAGS: u32 = 0x0000_0080 // NEWTIME
    | 0x0002_0000 // NEWNS
    | 0x0200_0000 // NEWCGROUP
    | 0x0400_0000 // NEWUTS
    | 0x0800_0000 // NEWIPC
    | 0x1000_0000 // NEWUSER
    | 0x2000_0000 // NEWPID
    | 0x4000_0000; // NEWNET

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Route file opens to the supervisor (the Sentry layer).
    pub notify_opens: bool,
    /// Send unknown syscalls to the supervisor (to log and allow) instead of refusing them.
    pub learn: bool,
}

impl Options {
    pub fn needs_listener(&self) -> bool {
        self.notify_opens || self.learn
    }
}

fn stmt(code: u16, k: u32) -> sock_filter {
    sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}
fn jump(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter { code, jt, jf, k }
}
fn errno(e: i32) -> u32 {
    RET_ERRNO | (e as u32 & 0xffff)
}

fn each(p: &mut Vec<sock_filter>, t: Table, ret: u32) {
    for &(nr, _) in t {
        p.push(jump(JEQ_K, nr as u32, 0, 1));
        p.push(stmt(RET_K, ret));
    }
}

/// `if nr == syscall { block }`. Every path through `block` must return.
fn guarded(p: &mut Vec<sock_filter>, nr: i64, block: Vec<sock_filter>) {
    assert!(block.len() < 256, "BPF block too long");
    p.push(jump(JEQ_K, nr as u32, 0, block.len() as u8));
    p.extend(block);
}

/// Allow the call only if the low 32 bits of `arg_off` equal one of `values`.
fn arg_in(arg_off: u32, values: &[u32], deny: u32) -> Vec<sock_filter> {
    let mut b = vec![stmt(LD_W_ABS, arg_off)];
    for &v in values {
        b.push(jump(JEQ_K, v, 0, 1));
        b.push(stmt(RET_K, RET_ALLOW));
    }
    b.push(stmt(RET_K, deny));
    b
}

pub fn build(o: &Options) -> Vec<sock_filter> {
    let mut p = vec![
        // Wrong architecture (e.g. the 32-bit ABI) -> kill.
        stmt(LD_W_ABS, OFF_ARCH),
        jump(JEQ_K, AUDIT_ARCH, 1, 0),
        stmt(RET_K, RET_KILL_PROCESS),
        stmt(LD_W_ABS, OFF_NR),
    ];
    // x32 ABI syscalls on x86_64 -> kill.
    #[cfg(target_arch = "x86_64")]
    {
        p.push(jump(JGE_K, 0x4000_0000, 0, 1));
        p.push(stmt(RET_K, RET_KILL_PROCESS));
    }

    let open_ret = if o.notify_opens {
        RET_USER_NOTIF
    } else {
        RET_ALLOW
    };
    each(&mut p, table::OPENS, open_ret);
    each(&mut p, table::OPENS_ARCH, open_ret);
    each(&mut p, table::FALLBACK, errno(libc::ENOSYS));
    each(&mut p, table::DENY, errno(libc::EPERM));

    // clone(): threads and processes yes, new namespaces no.
    guarded(
        &mut p,
        libc::SYS_clone,
        vec![
            stmt(LD_W_ABS, OFF_ARG0_LO),
            jump(JSET_K, CLONE_NS_FLAGS, 0, 1),
            stmt(RET_K, errno(libc::EPERM)),
            stmt(RET_K, RET_ALLOW),
        ],
    );
    // Sockets: AF_UNIX only (there is no network in the namespace anyway).
    for nr in [libc::SYS_socket, libc::SYS_socketpair] {
        guarded(
            &mut p,
            nr,
            arg_in(
                OFF_ARG0_LO,
                &[libc::AF_UNIX as u32],
                errno(libc::EAFNOSUPPORT),
            ),
        );
    }
    // ioctl: terminal queries and fd flags only.
    let ioctls: Vec<u32> = table::IOCTLS.iter().map(|&(v, _)| v).collect();
    guarded(
        &mut p,
        libc::SYS_ioctl,
        arg_in(OFF_ARG1_LO, &ioctls, errno(libc::ENOTTY)),
    );

    each(&mut p, table::ALLOW, RET_ALLOW);
    each(&mut p, table::ALLOW_NEW, RET_ALLOW);
    each(&mut p, table::ALLOW_ARCH, RET_ALLOW);

    p.push(stmt(
        RET_K,
        if o.learn {
            RET_USER_NOTIF
        } else {
            errno(libc::ENOSYS)
        },
    ));
    p
}

const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: libc::c_ulong = 1 << 3;

/// Install the filter on the calling thread. Returns the notification
/// listener when one was requested. Needs PR_SET_NO_NEW_PRIVS first.
pub fn install(prog: &[sock_filter], listener: bool) -> Result<Option<OwnedFd>, String> {
    let fprog = libc::sock_fprog {
        len: prog.len() as u16,
        filter: prog.as_ptr() as *mut _,
    };
    let flags = if listener {
        SECCOMP_FILTER_FLAG_NEW_LISTENER
    } else {
        0
    };
    let r = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            flags,
            &fprog as *const libc::sock_fprog,
        )
    };
    if r < 0 {
        return Err(last_err("installing seccomp filter"));
    }
    Ok(if listener {
        Some(unsafe { OwnedFd::from_raw_fd(r as i32) })
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A tiny classic-BPF interpreter, enough to check the program's decisions.
    fn eval(p: &[sock_filter], nr: i64, args: [u64; 2]) -> u32 {
        let data = |off: u32| -> u32 {
            match off {
                OFF_NR => nr as u32,
                OFF_ARCH => AUDIT_ARCH,
                OFF_ARG0_LO => args[0] as u32,
                OFF_ARG1_LO => args[1] as u32,
                _ => panic!("unexpected load at {off}"),
            }
        };
        let (mut pc, mut acc) = (0usize, 0u32);
        loop {
            let i = p[pc];
            match i.code {
                LD_W_ABS => acc = data(i.k),
                RET_K => return i.k,
                JEQ_K | JSET_K | 0x35 => {
                    let hit = match i.code {
                        JEQ_K => acc == i.k,
                        JSET_K => acc & i.k != 0,
                        _ => acc >= i.k,
                    };
                    pc += if hit { i.jt as usize } else { i.jf as usize };
                }
                c => panic!("unknown opcode {c:#x}"),
            }
            pc += 1;
        }
    }

    fn prog() -> Vec<sock_filter> {
        build(&Options {
            notify_opens: true,
            learn: false,
        })
    }

    #[test]
    fn decisions() {
        let p = prog();
        assert_eq!(eval(&p, libc::SYS_read, [0, 0]), RET_ALLOW);
        assert_eq!(eval(&p, libc::SYS_openat, [0, 0]), RET_USER_NOTIF);
        assert_eq!(eval(&p, libc::SYS_openat2, [0, 0]), errno(libc::ENOSYS));
        assert_eq!(eval(&p, libc::SYS_ptrace, [0, 0]), errno(libc::EPERM));
        assert_eq!(eval(&p, libc::SYS_pidfd_getfd, [0, 0]), errno(libc::EPERM));
        assert_eq!(
            eval(&p, libc::SYS_io_uring_setup, [0, 0]),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval(&p, 999_999, [0, 0]),
            errno(libc::ENOSYS),
            "unknown syscalls are refused"
        );
    }

    #[test]
    fn argument_checks() {
        let p = prog();
        let thread = (libc::CLONE_VM | libc::CLONE_THREAD | libc::CLONE_SIGHAND) as u64;
        assert_eq!(eval(&p, libc::SYS_clone, [thread, 0]), RET_ALLOW);
        assert_eq!(
            eval(&p, libc::SYS_clone, [libc::CLONE_NEWUSER as u64, 0]),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval(&p, libc::SYS_clone, [0x80, 0]),
            errno(libc::EPERM),
            "CLONE_NEWTIME"
        );
        assert_eq!(
            eval(&p, libc::SYS_socket, [libc::AF_UNIX as u64, 0]),
            RET_ALLOW
        );
        assert_eq!(
            eval(&p, libc::SYS_socket, [libc::AF_INET as u64, 0]),
            errno(libc::EAFNOSUPPORT)
        );
        assert_eq!(
            eval(&p, libc::SYS_socket, [libc::AF_NETLINK as u64, 0]),
            errno(libc::EAFNOSUPPORT)
        );
        assert_eq!(
            eval(&p, libc::SYS_socketpair, [libc::AF_INET6 as u64, 0]),
            errno(libc::EAFNOSUPPORT)
        );
        assert_eq!(eval(&p, libc::SYS_ioctl, [1, 0x5401]), RET_ALLOW, "TCGETS");
        assert_eq!(
            eval(&p, libc::SYS_ioctl, [1, 0x5412]),
            errno(libc::ENOTTY),
            "TIOCSTI"
        );
    }

    #[test]
    fn modes() {
        let plain = build(&Options {
            notify_opens: false,
            learn: false,
        });
        assert_eq!(eval(&plain, libc::SYS_openat, [0, 0]), RET_ALLOW);
        let learn = build(&Options {
            notify_opens: false,
            learn: true,
        });
        assert_eq!(eval(&learn, 999_999, [0, 0]), RET_USER_NOTIF);
        assert!(
            prog().len() < 4096,
            "BPF programs are limited to 4096 instructions"
        );
    }

    #[test]
    fn tables_are_disjoint() {
        let allow: HashSet<i64> = table::ALLOW
            .iter()
            .chain(table::ALLOW_NEW)
            .chain(table::ALLOW_ARCH)
            .map(|t| t.0)
            .collect();
        for &(nr, name) in table::DENY
            .iter()
            .chain(table::FALLBACK)
            .chain(table::OPENS)
            .chain(table::OPENS_ARCH)
        {
            assert!(
                !allow.contains(&nr),
                "{name} is both allowed and special-cased"
            );
        }
        for nr in [
            libc::SYS_clone,
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_ioctl,
        ] {
            assert!(
                !allow.contains(&nr),
                "argument-checked syscall {nr} must not be in ALLOW"
            );
        }
    }
}
