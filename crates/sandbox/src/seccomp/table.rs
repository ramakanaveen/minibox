//! Which system calls a sandboxed job may make.
//!
//! This is an **allow-list**: anything not named here fails with ENOSYS.
//! It was built by profiling Python (Polars, DuckDB, PyArrow), sh and
//! coreutils with `minibox run --learn`. A few calls get argument checks in
//! `filter.rs` (clone, socket, socketpair, ioctl), and file opens go to the
//! supervisor when the Sentry layer is on.

macro_rules! sys {
    ($($name:ident),* $(,)?) => { &[$((libc::$name as i64, stringify!($name))),*] };
}

pub type Table = &'static [(i64, &'static str)];

/// Allowed with any arguments.
pub const ALLOW: Table = sys![
    // I/O on descriptors the job already holds
    SYS_read, SYS_write, SYS_readv, SYS_writev, SYS_pread64, SYS_pwrite64,
    SYS_preadv, SYS_pwritev, SYS_preadv2, SYS_pwritev2, SYS_lseek, SYS_close,
    SYS_close_range, SYS_dup, SYS_dup3, SYS_fcntl, SYS_flock, SYS_fsync,
    SYS_fdatasync, SYS_sync_file_range, SYS_fallocate, SYS_ftruncate,
    SYS_fadvise64, SYS_readahead, SYS_sendfile, SYS_copy_file_range,
    SYS_splice, SYS_tee, SYS_vmsplice, SYS_pipe2,
    // metadata and directory operations (confined by the mount namespace and Landlock)
    SYS_fstat, SYS_newfstatat, SYS_statx, SYS_statfs, SYS_fstatfs,
    SYS_getdents64, SYS_faccessat, SYS_faccessat2, SYS_readlinkat,
    SYS_mkdirat, SYS_unlinkat, SYS_renameat, SYS_renameat2, SYS_linkat,
    SYS_symlinkat, SYS_mknodat, SYS_fchmod, SYS_fchmodat, SYS_fchown,
    SYS_fchownat, SYS_utimensat, SYS_truncate, SYS_getcwd, SYS_chdir,
    SYS_fchdir, SYS_umask, SYS_getxattr, SYS_lgetxattr, SYS_fgetxattr,
    SYS_listxattr, SYS_llistxattr, SYS_flistxattr, SYS_setxattr,
    SYS_lsetxattr, SYS_fsetxattr, SYS_removexattr, SYS_lremovexattr,
    SYS_fremovexattr, SYS_inotify_init1, SYS_inotify_add_watch,
    SYS_inotify_rm_watch, SYS_sync, SYS_syncfs,
    // memory
    SYS_mmap, SYS_munmap, SYS_mprotect, SYS_mremap, SYS_msync, SYS_mincore,
    SYS_madvise, SYS_brk, SYS_mlock, SYS_munlock, SYS_mlock2, SYS_munlockall,
    SYS_mbind, SYS_get_mempolicy, SYS_set_mempolicy, SYS_memfd_create,
    SYS_membarrier, SYS_pkey_alloc, SYS_pkey_free, SYS_pkey_mprotect,
    // processes and threads (clone is argument-checked)
    SYS_execve, SYS_execveat, SYS_exit, SYS_exit_group, SYS_wait4, SYS_waitid,
    SYS_set_tid_address, SYS_set_robust_list, SYS_futex, SYS_rseq,
    SYS_getpid, SYS_getppid, SYS_gettid, SYS_getuid, SYS_geteuid, SYS_getgid,
    SYS_getegid, SYS_getgroups, SYS_getresuid, SYS_getresgid, SYS_getpgid,
    SYS_setpgid, SYS_getsid, SYS_setsid, SYS_prctl, SYS_capget, SYS_capset,
    SYS_getrlimit, SYS_setrlimit, SYS_prlimit64, SYS_getrusage,
    SYS_getpriority, SYS_setpriority, SYS_sched_yield, SYS_sched_getaffinity,
    SYS_sched_setaffinity, SYS_sched_getparam, SYS_sched_setparam,
    SYS_sched_getscheduler, SYS_sched_setscheduler, SYS_sched_getattr,
    SYS_sched_setattr, SYS_sched_get_priority_max, SYS_sched_get_priority_min,
    SYS_sched_rr_get_interval, SYS_getcpu, SYS_restart_syscall,
    // signals (the PID namespace and Landlock scoping keep these inside the sandbox)
    SYS_rt_sigaction, SYS_rt_sigprocmask, SYS_rt_sigreturn, SYS_rt_sigsuspend,
    SYS_rt_sigpending, SYS_rt_sigtimedwait, SYS_rt_sigqueueinfo,
    SYS_rt_tgsigqueueinfo, SYS_sigaltstack, SYS_kill, SYS_tkill, SYS_tgkill,
    // waiting and time
    SYS_ppoll, SYS_pselect6, SYS_epoll_create1, SYS_epoll_ctl, SYS_epoll_pwait,
    SYS_epoll_pwait2, SYS_eventfd2, SYS_signalfd4, SYS_timerfd_create,
    SYS_timerfd_settime, SYS_timerfd_gettime, SYS_nanosleep, SYS_clock_nanosleep,
    SYS_clock_gettime, SYS_clock_getres, SYS_gettimeofday, SYS_getitimer,
    SYS_setitimer, SYS_timer_create, SYS_timer_settime, SYS_timer_gettime,
    SYS_timer_getoverrun, SYS_timer_delete, SYS_times, SYS_sysinfo, SYS_uname,
    SYS_getrandom,
    // sockets: only AF_UNIX can be created (see filter.rs); the network namespace is empty
    SYS_connect, SYS_bind, SYS_listen, SYS_accept, SYS_accept4, SYS_getsockname,
    SYS_getpeername, SYS_sendto, SYS_recvfrom, SYS_sendmsg, SYS_recvmsg,
    SYS_sendmmsg, SYS_recvmmsg, SYS_shutdown, SYS_setsockopt, SYS_getsockopt,
    // System V IPC, private to the sandbox's IPC namespace
    SYS_shmget, SYS_shmat, SYS_shmdt, SYS_shmctl, SYS_semget, SYS_semop,
    SYS_semctl, SYS_semtimedop, SYS_msgget, SYS_msgsnd, SYS_msgrcv, SYS_msgctl,
];

/// Calls newer than the libc crate's constants (same number on every arch).
pub const ALLOW_NEW: Table = &[(451, "SYS_cachestat")];

/// x86_64-only legacy entry points of calls allowed above.
#[cfg(target_arch = "x86_64")]
pub const ALLOW_ARCH: Table = sys![
    SYS_stat, SYS_lstat, SYS_access, SYS_pipe, SYS_select, SYS_poll, SYS_dup2,
    SYS_epoll_create, SYS_epoll_wait, SYS_eventfd, SYS_signalfd, SYS_inotify_init,
    SYS_getdents, SYS_readlink, SYS_mkdir, SYS_rmdir, SYS_unlink, SYS_rename,
    SYS_link, SYS_symlink, SYS_chmod, SYS_chown, SYS_lchown, SYS_mknod,
    SYS_fork, SYS_vfork, SYS_time, SYS_alarm, SYS_pause, SYS_getpgrp, SYS_utime,
    SYS_utimes, SYS_futimesat, SYS_arch_prctl,
];
#[cfg(not(target_arch = "x86_64"))]
pub const ALLOW_ARCH: Table = &[];

/// Names of the x86_64-only entries above, available on every arch so the
/// generated Docker profile covers both architectures.
pub const X86_LEGACY_NAMES: &[&str] = &[
    "stat", "lstat", "access", "pipe", "select", "poll", "dup2", "epoll_create",
    "epoll_wait", "eventfd", "signalfd", "inotify_init", "getdents", "readlink",
    "mkdir", "rmdir", "unlink", "rename", "link", "symlink", "chmod", "chown",
    "lchown", "mknod", "fork", "vfork", "time", "alarm", "pause", "getpgrp",
    "utime", "utimes", "futimesat", "arch_prctl", "open", "creat",
];

/// What the *worker container* needs on top of the job allow-list: building
/// sandboxes (namespaces, mounts, Landlock, seccomp), running the supervisor,
/// and the worker's own networking to Redis.
pub const WORKER_EXTRA_NAMES: &[&str] = &[
    "clone", "clone3", "socket", "socketpair", "ioctl", "openat", "openat2",
    "mount", "umount2", "pivot_root", "sethostname", "seccomp",
    "landlock_create_ruleset", "landlock_add_rule", "landlock_restrict_self",
];

/// File opens: emulated by the Sentry when it's on, plain allowed otherwise.
pub const OPENS: Table = sys![SYS_openat];
#[cfg(target_arch = "x86_64")]
pub const OPENS_ARCH: Table = sys![SYS_open, SYS_creat];
#[cfg(not(target_arch = "x86_64"))]
pub const OPENS_ARCH: Table = &[];

/// Refused with ENOSYS so libc falls back to a call we can inspect.
pub const FALLBACK: Table = sys![SYS_openat2, SYS_clone3];

/// Explicitly refused with EPERM (they'd fail with ENOSYS anyway; listing
/// them documents intent and keeps them out of the allow-list by mistake).
pub const DENY: Table = sys![
    SYS_ptrace, SYS_process_vm_readv, SYS_process_vm_writev, SYS_kcmp,
    SYS_pidfd_open, SYS_pidfd_getfd, SYS_pidfd_send_signal, SYS_get_robust_list,
    SYS_bpf, SYS_perf_event_open, SYS_userfaultfd, SYS_io_uring_setup,
    SYS_io_uring_enter, SYS_io_uring_register, SYS_keyctl, SYS_add_key,
    SYS_request_key, SYS_mount, SYS_umount2, SYS_pivot_root, SYS_chroot,
    SYS_unshare, SYS_setns, SYS_open_tree, SYS_move_mount, SYS_fsopen,
    SYS_fsconfig, SYS_fsmount, SYS_fspick, SYS_mount_setattr,
    SYS_name_to_handle_at, SYS_open_by_handle_at, SYS_init_module,
    SYS_finit_module, SYS_delete_module, SYS_kexec_load, SYS_kexec_file_load,
    SYS_fanotify_init, SYS_quotactl, SYS_swapon, SYS_swapoff, SYS_reboot,
    SYS_acct, SYS_settimeofday, SYS_clock_settime, SYS_clock_adjtime,
    SYS_adjtimex, SYS_syslog, SYS_personality, SYS_seccomp,
    SYS_landlock_create_ruleset, SYS_landlock_add_rule, SYS_landlock_restrict_self,
    SYS_migrate_pages, SYS_move_pages, SYS_process_madvise, SYS_setuid,
    SYS_setgid, SYS_setreuid, SYS_setregid, SYS_setresuid, SYS_setresgid,
    SYS_setfsuid, SYS_setfsgid, SYS_setgroups, SYS_sethostname,
    SYS_setdomainname, SYS_vhangup,
];

/// ioctl requests allowed (asm-generic numbers, same on x86_64 and arm64).
pub const IOCTLS: &[(u32, &str)] = &[
    (0x5401, "TCGETS"),
    (0x5413, "TIOCGWINSZ"),
    (0x540F, "TIOCGPGRP"),
    (0x541B, "FIONREAD"),
    (0x5421, "FIONBIO"),
    (0x5450, "FIONCLEX"),
    (0x5451, "FIOCLEX"),
];

/// Human-readable name for log messages ("openat", or the number).
pub fn name_of(nr: i64) -> String {
    [ALLOW, ALLOW_NEW, ALLOW_ARCH, OPENS, OPENS_ARCH, FALLBACK, DENY]
        .iter()
        .flat_map(|t| t.iter())
        .find(|(n, _)| *n == nr)
        .map(|(_, s)| s.trim_start_matches("SYS_").to_string())
        .unwrap_or_else(|| format!("syscall#{nr}"))
}
