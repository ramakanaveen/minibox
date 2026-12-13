//! Builds the classic-BPF seccomp program that runs inside the kernel for
//! every system call the sandboxed process makes.
//!
//! Each syscall gets one of three fates:
//!   * ALLOW      - runs normally on the host kernel (memory, time, read/write on fds...)
//!   * USER_NOTIF - the call is paused and handed to the supervisor, which emulates it
//!   * ERRNO      - refused outright, the kernel never sees it

use libc::sock_filter;

// BPF opcodes
const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; //    BPF_JMP | BPF_JEQ | BPF_K
const JSET_K: u16 = 0x45; //   BPF_JMP | BPF_JSET | BPF_K
#[cfg(target_arch = "x86_64")]
const JGE_K: u16 = 0x35; //    BPF_JMP | BPF_JGE | BPF_K
const RET_K: u16 = 0x06; //    BPF_RET | BPF_K

// seccomp return values
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_USER_NOTIF: u32 = 0x7fc0_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_KILL_PROCESS: u32 = 0x8000_0000;

// offsets into struct seccomp_data
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LO: u32 = 16; // little-endian: low 32 bits of args[0]

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

/// Namespace flags a sandboxed process may not pass to clone().
const CLONE_NS_FLAGS: u32 = 0x0002_0000 // NEWNS
    | 0x0200_0000 // NEWCGROUP
    | 0x0400_0000 // NEWUTS
    | 0x0800_0000 // NEWIPC
    | 0x1000_0000 // NEWUSER
    | 0x2000_0000 // NEWPID
    | 0x4000_0000; // NEWNET

fn stmt(code: u16, k: u32) -> sock_filter {
    sock_filter { code, jt: 0, jf: 0, k }
}
fn jump(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter { code, jt, jf, k }
}

/// Syscalls the supervisor emulates.
pub fn notified_syscalls() -> Vec<i64> {
    #[allow(unused_mut)]
    let mut v = vec![
        libc::SYS_openat,
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_unlinkat,
        libc::SYS_mkdirat,
        libc::SYS_connect,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend_from_slice(&[
        libc::SYS_open,
        libc::SYS_creat,
        libc::SYS_unlink,
        libc::SYS_rmdir,
        libc::SYS_mkdir,
    ]);
    v
}

/// Syscalls refused outright, with the errno returned.
pub fn denied_syscalls() -> Vec<(i64, i32)> {
    use libc::*;
    let mut v = vec![
        // Force libc to fall back to plain openat/clone, which we can inspect.
        (SYS_openat2, ENOSYS),
        (SYS_clone3, ENOSYS),
        // io_uring can open files and sockets without making those syscalls.
        (SYS_io_uring_setup, EPERM),
        (SYS_io_uring_enter, EPERM),
        (SYS_io_uring_register, EPERM),
        // Poking at other processes' memory.
        (SYS_ptrace, EPERM),
        (SYS_process_vm_readv, EPERM),
        (SYS_process_vm_writev, EPERM),
        // Classic container escape: open files by handle, bypassing paths.
        (SYS_name_to_handle_at, EPERM),
        (SYS_open_by_handle_at, EPERM),
        // Path-based writes not emulated yet (v1): refuse rather than allow.
        (SYS_renameat, EPERM),
        (SYS_renameat2, EPERM),
        (SYS_linkat, EPERM),
        (SYS_symlinkat, EPERM),
        (SYS_fchmodat, EPERM),
        (SYS_fchownat, EPERM),
        (SYS_truncate, EPERM),
        (SYS_mknodat, EPERM),
        // Kernel attack surface a sandboxed program has no business touching.
        (SYS_unshare, EPERM),
        (SYS_setns, EPERM),
        (SYS_mount, EPERM),
        (SYS_umount2, EPERM),
        (SYS_pivot_root, EPERM),
        (SYS_chroot, EPERM),
        (SYS_bpf, EPERM),
        (SYS_perf_event_open, EPERM),
        (SYS_userfaultfd, EPERM),
        (SYS_keyctl, EPERM),
        (SYS_add_key, EPERM),
        (SYS_request_key, EPERM),
        (SYS_init_module, EPERM),
        (SYS_finit_module, EPERM),
        (SYS_delete_module, EPERM),
        (SYS_kexec_load, EPERM),
        (SYS_fanotify_init, EPERM),
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend_from_slice(&[
        (SYS_rename, EPERM),
        (SYS_link, EPERM),
        (SYS_symlink, EPERM),
        (SYS_chmod, EPERM),
        (SYS_chown, EPERM),
        (SYS_lchown, EPERM),
        (SYS_mknod, EPERM),
    ]);
    v
}

/// Assemble the BPF program.
pub fn build(allow_inet: bool) -> Vec<sock_filter> {
    let mut p = Vec::new();

    // 1. Wrong architecture (e.g. 32-bit syscall ABI) -> kill.
    p.push(stmt(LD_W_ABS, OFF_ARCH));
    p.push(jump(JEQ_K, AUDIT_ARCH, 1, 0));
    p.push(stmt(RET_K, RET_KILL_PROCESS));

    p.push(stmt(LD_W_ABS, OFF_NR));

    // 2. x32 ABI syscalls on x86_64 -> kill.
    #[cfg(target_arch = "x86_64")]
    {
        p.push(jump(JGE_K, 0x4000_0000, 0, 1));
        p.push(stmt(RET_K, RET_KILL_PROCESS));
    }

    // 3. Emulated syscalls -> supervisor.
    for nr in notified_syscalls() {
        p.push(jump(JEQ_K, nr as u32, 0, 1));
        p.push(stmt(RET_K, RET_USER_NOTIF));
    }

    // 4. Refused syscalls.
    for (nr, errno) in denied_syscalls() {
        p.push(jump(JEQ_K, nr as u32, 0, 1));
        p.push(stmt(RET_K, RET_ERRNO | (errno as u32 & 0xffff)));
    }

    // 5. clone(): no new namespaces.  (accumulator still holds nr)
    p.push(jump(JEQ_K, libc::SYS_clone as u32, 0, 4));
    p.push(stmt(LD_W_ABS, OFF_ARG0_LO));
    p.push(jump(JSET_K, CLONE_NS_FLAGS, 0, 1));
    p.push(stmt(RET_K, RET_ERRNO | libc::EPERM as u32));
    p.push(stmt(RET_K, RET_ALLOW));

    // 6. socket(): only AF_UNIX unless networking was granted.
    if !allow_inet {
        p.push(jump(JEQ_K, libc::SYS_socket as u32, 0, 4));
        p.push(stmt(LD_W_ABS, OFF_ARG0_LO));
        p.push(jump(JEQ_K, libc::AF_UNIX as u32, 0, 1));
        p.push(stmt(RET_K, RET_ALLOW));
        p.push(stmt(RET_K, RET_ERRNO | libc::EAFNOSUPPORT as u32));
    }

    // 7. Everything else runs natively.
    p.push(stmt(RET_K, RET_ALLOW));
    p
}
