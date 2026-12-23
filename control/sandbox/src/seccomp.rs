//! Zero-dependency Linux seccomp-BPF syscall filtering.
//!
//! Enforces syscall boundaries inside the Linux kernel itself:
//! - Every sandbox profile blocks kernel-escape and host-mutation syscalls
//!   (`ptrace`, `mount`, `umount2`, `pivot_root`, `reboot`, `kexec_load`,
//!   `kexec_file_load`, `init_module`, `finit_module`, `delete_module`,
//!   `swapon`, `swapoff`, `bpf`, `userfaultfd`, `settimeofday`, `clock_settime`)
//!   with `EPERM`.
//! - The `inspect` (read-only) profile additionally blocks filesystem-writing
//!   syscalls (`open`/`openat` with write/create/truncate flags, `openat2`,
//!   `creat`, `unlink`/`unlinkat`, `mkdir`/`mkdirat`, `rmdir`,
//!   `rename`/`renameat`/`renameat2`, `chmod`/`fchmod`/`fchmodat`,
//!   `chown`/`fchown`/`lchown`/`fchownat`, `truncate`/`ftruncate`,
//!   `link`/`linkat`, `symlink`/`symlinkat`) with `EACCES`.

use crate::SandboxProfile;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeccompReport {
    pub supported: bool,
    pub reason: Option<String>,
}

/// Probe whether this host kernel supports `PR_SET_SECCOMP` BPF filters.
pub fn probe_seccomp() -> SeccompReport {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if status.lines().any(|line| line.starts_with("Seccomp:")) {
                return SeccompReport {
                    supported: true,
                    reason: None,
                };
            }
        }
        SeccompReport {
            supported: false,
            reason: Some("kernel does not expose Seccomp in /proc/self/status".into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        SeccompReport {
            supported: false,
            reason: Some("seccomp-BPF is only available on Linux".into()),
        }
    }
}

/// Linux BPF instruction (`struct sock_filter`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

// BPF opcodes
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

// seccomp_data offsets
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARG1_LO: u32 = 16 + 8; // args[1] low 32 bits (little-endian)
const OFFSET_ARG2_LO: u32 = 16 + 16; // args[2] low 32 bits (little-endian)

// seccomp return values
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const EPERM: u32 = 1;
const EACCES: u32 = 13;

// Open flags indicating write/create/truncate/append intent.
const WRITE_OPEN_FLAGS: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0200 | 0x0400;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

#[cfg(target_arch = "x86_64")]
mod syscalls {
    pub const BLOCKED_ALWAYS: &[u32] = &[
        101, // ptrace
        155, // pivot_root
        164, // settimeofday
        165, // mount
        166, // umount2
        167, // swapon
        168, // swapoff
        169, // reboot
        175, // init_module
        176, // delete_module
        227, // clock_settime
        246, // kexec_load
        313, // finit_module
        320, // kexec_file_load
        321, // bpf
        323, // userfaultfd
    ];

    pub const OPEN_NR: Option<u32> = Some(2);
    pub const OPENAT_NR: u32 = 257;

    pub const BLOCKED_INSPECT: &[u32] = &[
        76,  // truncate
        77,  // ftruncate
        82,  // rename
        83,  // mkdir
        84,  // rmdir
        85,  // creat
        86,  // link
        87,  // unlink
        88,  // symlink
        90,  // chmod
        91,  // fchmod
        92,  // chown
        93,  // fchown
        94,  // lchown
        258, // mkdirat
        260, // fchownat
        263, // unlinkat
        264, // renameat
        265, // linkat
        266, // symlinkat
        268, // fchmodat
        316, // renameat2
        437, // openat2
    ];
}

#[cfg(target_arch = "aarch64")]
mod syscalls {
    pub const BLOCKED_ALWAYS: &[u32] = &[
        117, // ptrace
        41,  // pivot_root
        170, // settimeofday
        40,  // mount
        39,  // umount2
        224, // swapon
        225, // swapoff
        142, // reboot
        105, // init_module
        106, // delete_module
        112, // clock_settime
        104, // kexec_load
        273, // finit_module
        294, // kexec_file_load
        280, // bpf
        282, // userfaultfd
    ];

    pub const OPEN_NR: Option<u32> = None;
    pub const OPENAT_NR: u32 = 56;

    pub const BLOCKED_INSPECT: &[u32] = &[
        45,  // truncate
        46,  // ftruncate
        34,  // mkdirat
        35,  // unlinkat
        36,  // symlinkat
        37,  // linkat
        38,  // renameat
        52,  // fchmod
        53,  // fchmodat
        54,  // fchownat
        55,  // fchown
        276, // renameat2
        437, // openat2
    ];
}

const fn stmt(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// Build the seccomp-BPF filter program for `profile`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn build_filter(profile: SandboxProfile) -> Vec<SockFilter> {
    // Verify architecture matches so syscall numbers cannot be spoofed via compat ABI,
    // then load the syscall number into the accumulator.
    let mut prog = vec![
        stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARCH),
        jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH, 1, 0),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_NR),
    ];

    // Always block escape/host-mutation syscalls with EPERM.
    for &nr in syscalls::BLOCKED_ALWAYS {
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM));
    }

    // Read-only `inspect` profile: block all write/mutate filesystem syscalls with EACCES.
    if profile == SandboxProfile::Inspect {
        for &nr in syscalls::BLOCKED_INSPECT {
            prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
            prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES));
        }

        // openat(dirfd, pathname, flags, mode): block if flags has write/create/trunc/append
        prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, syscalls::OPENAT_NR, 0, 3));
        prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARG2_LO));
        prog.push(jump(BPF_JMP | BPF_JSET | BPF_K, WRITE_OPEN_FLAGS, 0, 1));
        prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES));

        // Reload syscall number for `open` check on x86_64.
        if let Some(open_nr) = syscalls::OPEN_NR {
            prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_NR));
            prog.push(jump(BPF_JMP | BPF_JEQ | BPF_K, open_nr, 0, 3));
            prog.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARG1_LO));
            prog.push(jump(BPF_JMP | BPF_JSET | BPF_K, WRITE_OPEN_FLAGS, 0, 1));
            prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EACCES));
        }
    }

    prog.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    prog
}

/// Install `PR_SET_NO_NEW_PRIVS` and the seccomp-BPF filter on the current thread.
/// Intended to be called inside a forked child (`pre_exec`) before `execve`.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn apply_seccomp(profile: SandboxProfile) -> Result<(), String> {
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_SET_SECCOMP: i32 = 22;
    const SECCOMP_MODE_FILTER: usize = 2;

    extern "C" {
        fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    }

    let filter = build_filter(profile);
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };

    let rc = unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if rc != 0 {
        return Err(format!(
            "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let rc = unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &prog as *const SockFprog as usize,
            0,
            0,
        )
    };
    if rc != 0 {
        return Err(format!(
            "prctl(PR_SET_SECCOMP) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn apply_seccomp(_profile: SandboxProfile) -> Result<(), String> {
    Err("seccomp-BPF is only available on Linux x86_64/aarch64".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_filter_is_stricter_than_user_write() {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let inspect = build_filter(SandboxProfile::Inspect);
            let user_write = build_filter(SandboxProfile::UserWrite);
            assert!(inspect.len() > user_write.len());
            assert_eq!(inspect.last().unwrap().k, SECCOMP_RET_ALLOW);
        }
    }
}
