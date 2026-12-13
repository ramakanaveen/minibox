//! Dropping privileges and applying resource limits, run in the job process
//! just before exec.

use crate::config::Limits;
use crate::sys::{check, last_err};

const PR_CAP_AMBIENT: i32 = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: u64 = 4;
const PR_SET_SECUREBITS: i32 = 28;
// NOROOT | NOROOT_LOCKED | NO_SETUID_FIXUP | NO_SETUID_FIXUP_LOCKED |
// KEEP_CAPS_LOCKED | NO_CAP_AMBIENT_RAISE | NO_CAP_AMBIENT_RAISE_LOCKED
const SECUREBITS_LOCKDOWN: u64 = 0x01 | 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Drop every capability (bounding, ambient, effective, permitted,
/// inheritable) and lock the securebits so they can't come back, even via a
/// uid-0 exec. The process holds capabilities only inside its own user
/// namespace at this point; this removes even those.
pub fn drop_all_caps() -> Result<(), String> {
    unsafe {
        for cap in 0..64 {
            if libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) != 0
                && crate::sys::errno() == libc::EINVAL
            {
                break; // past the last capability this kernel knows
            }
        }
        check(
            libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0),
            "clear ambient caps",
        )?;
        check(
            libc::prctl(PR_SET_SECUREBITS, SECUREBITS_LOCKDOWN, 0, 0, 0),
            "lock securebits",
        )?;
        let hdr = CapHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let data = [CapData::default(); 2];
        if libc::syscall(libc::SYS_capset, &hdr as *const CapHeader, data.as_ptr()) != 0 {
            return Err(last_err("capset"));
        }
    }
    Ok(())
}

/// Required before Landlock and seccomp without CAP_SYS_ADMIN, and makes
/// setuid binaries inert.
pub fn no_new_privs() -> Result<(), String> {
    check(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
        "PR_SET_NO_NEW_PRIVS",
    )
    .map(|_| ())
}

fn set(res: libc::__rlimit_resource_t, soft: u64, hard: u64, name: &str) -> Result<(), String> {
    let r = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    check(
        unsafe { libc::setrlimit(res, &r) },
        format!("setrlimit {name}"),
    )
    .map(|_| ())
}

pub fn apply_rlimits(l: &Limits) -> Result<(), String> {
    const MB: u64 = 1 << 20;
    set(libc::RLIMIT_NPROC, l.nproc, l.nproc, "NPROC")?;
    set(libc::RLIMIT_NOFILE, l.nofile, l.nofile, "NOFILE")?;
    set(
        libc::RLIMIT_FSIZE,
        l.fsize_mb * MB,
        l.fsize_mb * MB,
        "FSIZE",
    )?;
    set(libc::RLIMIT_CORE, 0, 0, "CORE")?;
    // SIGXCPU at the soft limit, SIGKILL one second later.
    set(libc::RLIMIT_CPU, l.cpu_secs, l.cpu_secs + 1, "CPU")?;
    set(libc::RLIMIT_MEMLOCK, 64 * 1024, 64 * 1024, "MEMLOCK")?;
    set(libc::RLIMIT_MSGQUEUE, 0, 0, "MSGQUEUE")?;
    if let Some(mb) = l.mem_mb {
        set(libc::RLIMIT_AS, mb * MB, mb * MB, "AS")?;
    }
    Ok(())
}
