//! Landlock: a kernel-enforced allow-list of filesystem access, plus (newer
//! kernels) TCP and signal/abstract-socket scoping. Independent of the
//! mount namespace and of seccomp, so it still holds if either is bypassed.

use crate::sys::{errno, last_err};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const SYS_CREATE_RULESET: libc::c_long = 444;
const SYS_ADD_RULE: libc::c_long = 445;
const SYS_RESTRICT_SELF: libc::c_long = 446;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;

// Filesystem rights.
pub const FS_EXECUTE: u64 = 1 << 0;
pub const FS_WRITE_FILE: u64 = 1 << 1;
pub const FS_READ_FILE: u64 = 1 << 2;
pub const FS_READ_DIR: u64 = 1 << 3;
pub const FS_REMOVE_DIR: u64 = 1 << 4;
pub const FS_REMOVE_FILE: u64 = 1 << 5;
pub const FS_MAKE_CHAR: u64 = 1 << 6;
pub const FS_MAKE_DIR: u64 = 1 << 7;
pub const FS_MAKE_REG: u64 = 1 << 8;
pub const FS_MAKE_SOCK: u64 = 1 << 9;
pub const FS_MAKE_FIFO: u64 = 1 << 10;
pub const FS_MAKE_BLOCK: u64 = 1 << 11;
pub const FS_MAKE_SYM: u64 = 1 << 12;
pub const FS_REFER: u64 = 1 << 13; // ABI 2
pub const FS_TRUNCATE: u64 = 1 << 14; // ABI 3
pub const FS_IOCTL_DEV: u64 = 1 << 15; // ABI 5
                                       // Network rights (ABI 4).
const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;
// Scopes (ABI 6).
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// Highest Landlock ABI the running kernel supports (0 = none).
pub fn abi() -> i32 {
    let r = unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if r < 0 {
        0
    } else {
        r as i32
    }
}

/// Every filesystem right this ABI understands.
pub fn fs_rights(abi: i32) -> u64 {
    let mut all = (1 << 13) - 1; // ABI 1: EXECUTE..MAKE_SYM
    if abi >= 2 {
        all |= FS_REFER;
    }
    if abi >= 3 {
        all |= FS_TRUNCATE;
    }
    if abi >= 5 {
        all |= FS_IOCTL_DEV;
    }
    all
}

/// Rights that make sense on a single file (Landlock rejects the others).
const FILE_RIGHTS: u64 = FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV;

/// Rules for the sandbox's own root (call after pivot_root):
///   read + execute everywhere, full access under `rw_dirs`, read/write on
///   `rw_files`; no TCP at all; no signals or abstract sockets outside.
/// Returns the ABI version enforced.
pub fn restrict(rw_dirs: &[&str], rw_files: &[&str]) -> Result<i32, String> {
    let abi = abi();
    if abi < 1 {
        return Err(
            "Landlock is not available in this kernel (needs 5.13+ with landlock in the LSM list)"
                .into(),
        );
    }
    let all = fs_rights(abi);
    let attr = RulesetAttr {
        handled_access_fs: all,
        handled_access_net: if abi >= 4 {
            NET_BIND_TCP | NET_CONNECT_TCP
        } else {
            0
        },
        scoped: if abi >= 6 {
            SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
        } else {
            0
        },
    };
    let size = match abi {
        1..=3 => 8,
        4 | 5 => 16,
        _ => std::mem::size_of::<RulesetAttr>(),
    };
    let fd = unsafe { libc::syscall(SYS_CREATE_RULESET, &attr as *const RulesetAttr, size, 0u32) };
    if fd < 0 {
        return Err(last_err("landlock_create_ruleset"));
    }
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };

    let read = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;
    add_rule(&ruleset, "/", read)?;
    for d in rw_dirs {
        add_rule(&ruleset, d, all)?;
    }
    for f in rw_files {
        add_rule(
            &ruleset,
            f,
            (FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE) & all & FILE_RIGHTS,
        )?;
    }
    if unsafe { libc::syscall(SYS_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) } != 0 {
        return Err(last_err("landlock_restrict_self"));
    }
    Ok(abi)
}

fn add_rule(ruleset: &OwnedFd, path: &str, access: u64) -> Result<(), String> {
    let c = CString::new(path).map_err(|_| "bad path".to_string())?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        if errno() == libc::ENOENT {
            return Ok(()); // optional mount not present
        }
        return Err(last_err(format!("landlock: open {path}")));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: fd.as_raw_fd(),
    };
    let r = unsafe {
        libc::syscall(
            SYS_ADD_RULE,
            ruleset.as_raw_fd(),
            RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0u32,
        )
    };
    if r != 0 {
        return Err(last_err(format!("landlock_add_rule {path}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_grow_with_abi() {
        assert_eq!(fs_rights(1), (1 << 13) - 1);
        assert!(fs_rights(2) & FS_REFER != 0);
        assert!(fs_rights(2) & FS_TRUNCATE == 0);
        assert!(fs_rights(3) & FS_TRUNCATE != 0);
        assert!(fs_rights(5) & FS_IOCTL_DEV != 0);
        assert_eq!(std::mem::size_of::<PathBeneathAttr>(), 12);
    }
}
