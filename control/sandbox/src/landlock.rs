//! Zero-dependency Linux Landlock LSM filesystem restriction.
//!
//! Probes whether the running Linux kernel has Landlock enabled and, when
//! available, restricts the child process so it may only read `read_only`
//! paths and write `read_write` paths (never the recovery core or arbitrary
//! host paths).

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandlockReport {
    pub supported: bool,
    pub abi_version: Option<i32>,
    pub reason: Option<String>,
}

#[cfg(target_os = "linux")]
mod linux_abi {
    // Syscall numbers are identical on x86_64 and aarch64.
    pub const SYS_LANDLOCK_CREATE_RULESET: i64 = 444;
    pub const SYS_LANDLOCK_ADD_RULE: i64 = 445;
    pub const SYS_LANDLOCK_RESTRICT_SELF: i64 = 446;

    pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    pub const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    pub const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    pub const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    pub const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    pub const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    pub const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    pub const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    pub const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    pub const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    pub const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    pub const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    pub const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    pub const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    pub const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

    pub const ACCESS_RO: u64 =
        LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;

    pub const ACCESS_RW: u64 = ACCESS_RO
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM;

    #[repr(C)]
    pub struct RulesetAttr {
        pub handled_access_fs: u64,
    }

    #[repr(C, packed)]
    pub struct PathBeneathAttr {
        pub allowed_access: u64,
        pub parent_fd: i32,
    }

    extern "C" {
        pub fn syscall(num: i64, ...) -> i64;
        pub fn close(fd: i32) -> i32;
        pub fn open(pathname: *const i8, flags: i32, ...) -> i32;
    }

    pub const O_PATH: i32 = 0o10000000;
    pub const O_CLOEXEC: i32 = 0o2000000;
}

/// Probe whether the running kernel supports Landlock LSM.
pub fn probe_landlock() -> LandlockReport {
    #[cfg(target_os = "linux")]
    {
        let abi = unsafe {
            linux_abi::syscall(
                linux_abi::SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<linux_abi::RulesetAttr>(),
                0usize,
                linux_abi::LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if abi > 0 {
            LandlockReport {
                supported: true,
                abi_version: Some(abi as i32),
                reason: None,
            }
        } else {
            let err = std::io::Error::last_os_error();
            LandlockReport {
                supported: false,
                abi_version: None,
                reason: Some(format!("landlock unavailable in kernel: {err}")),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        LandlockReport {
            supported: false,
            abi_version: None,
            reason: Some("Landlock is only available on Linux".into()),
        }
    }
}

/// Apply Landlock rules restricting filesystem access to `read_only` and
/// `read_write` directories.
///
/// Returns `Ok(true)` if Landlock was enforced, or `Ok(false)` if the kernel
/// does not have Landlock enabled (caller still enforces seccomp + namespaces).
pub fn apply_landlock(read_only: &[String], read_write: &[String]) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let report = probe_landlock();
        if !report.supported {
            return Ok(false);
        }

        let attr = linux_abi::RulesetAttr {
            handled_access_fs: linux_abi::ACCESS_RW,
        };
        let ruleset_fd = unsafe {
            linux_abi::syscall(
                linux_abi::SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const linux_abi::RulesetAttr,
                std::mem::size_of::<linux_abi::RulesetAttr>(),
                0u32,
            )
        };
        if ruleset_fd < 0 {
            return Err(format!(
                "landlock_create_ruleset failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let add_path = |path: &str, access: u64| {
            let Ok(cpath) = CString::new(path) else {
                return;
            };
            let fd = unsafe {
                linux_abi::open(cpath.as_ptr(), linux_abi::O_PATH | linux_abi::O_CLOEXEC)
            };
            if fd < 0 {
                return;
            }
            let rule = linux_abi::PathBeneathAttr {
                allowed_access: access,
                parent_fd: fd,
            };
            unsafe {
                linux_abi::syscall(
                    linux_abi::SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd as i32,
                    linux_abi::LANDLOCK_RULE_PATH_BENEATH,
                    &rule as *const linux_abi::PathBeneathAttr,
                    0u32,
                );
                linux_abi::close(fd);
            }
        };

        for ro in read_only {
            add_path(ro, linux_abi::ACCESS_RO);
        }
        for rw in read_write {
            add_path(rw, linux_abi::ACCESS_RW);
        }

        let rc = unsafe {
            linux_abi::syscall(
                linux_abi::SYS_LANDLOCK_RESTRICT_SELF,
                ruleset_fd as i32,
                0u32,
            )
        };
        unsafe { linux_abi::close(ruleset_fd as i32) };
        if rc < 0 {
            return Err(format!(
                "landlock_restrict_self failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (read_only, read_write);
        Ok(false)
    }
}
