//! Real Linux kernel isolation provisioner: namespaces (user + network),
//! Landlock LSM, seccomp-BPF syscall filters, and POSIX resource limits.
//!
//! Works without root via unprivileged user namespaces (`CLONE_NEWUSER`) so
//! `inspect`, `user-write`, `system-write`, and `privileged` profiles are
//! enforced by the Linux kernel itself — even if a process bypasses `agentd`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::landlock::{apply_landlock, probe_landlock, LandlockReport};
use crate::seccomp::{apply_seccomp, probe_seccomp, SeccompReport};
use crate::{SandboxError, SandboxHandle, SandboxProvisioner, SandboxSpec, SandboxStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolationReport {
    pub user_ns: bool,
    pub net_ns: bool,
    pub seccomp: SeccompReport,
    pub landlock: LandlockReport,
}

impl IsolationReport {
    pub fn probe() -> Self {
        let (user_ns, net_ns) = probe_namespaces();
        Self {
            user_ns,
            net_ns,
            seccomp: probe_seccomp(),
            landlock: probe_landlock(),
        }
    }

    pub fn summary(&self) -> String {
        let mut active = Vec::new();
        if self.user_ns {
            active.push("user-ns");
        }
        if self.net_ns {
            active.push("net-ns");
        }
        if self.seccomp.supported {
            active.push("seccomp-bpf");
        }
        if self.landlock.supported {
            active.push("landlock");
        }
        if active.is_empty() {
            "none (simulated)".into()
        } else {
            active.join(" + ")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub enforced: Vec<String>,
}

/// Executes a `SandboxSpec` inside real Linux kernel isolation and captures
/// its exit code, stdout, and stderr.
pub fn exec_isolated(
    spec: &SandboxSpec,
    workdir: Option<&Path>,
) -> Result<ExecOutput, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;

        let report = IsolationReport::probe();
        let mut enforced = Vec::new();
        let isolate_net = !spec.limits.network && report.user_ns && report.net_ns;
        if isolate_net {
            enforced.push("user-ns".into());
            enforced.push("net-ns".into());
        }
        if report.landlock.supported {
            enforced.push(format!(
                "landlock-v{}",
                report.landlock.abi_version.unwrap_or(1)
            ));
        }
        if report.seccomp.supported {
            enforced.push(format!("seccomp-bpf({})", spec.profile.as_str()));
        }

        let profile = spec.profile;
        let read_only = spec.read_only.clone();
        let read_write = spec.read_write.clone();
        let use_seccomp = report.seccomp.supported;
        let use_landlock = report.landlock.supported;
        let cpu_secs = spec.timeout_secs;
        let mem_bytes = spec.limits.memory_bytes;

        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(dir) = workdir {
            cmd.current_dir(dir);
        }

        // Apply real Linux kernel isolation inside the forked child before execve.
        unsafe {
            cmd.pre_exec(move || {
                // 1. User + Network namespace isolation when network is disabled.
                if isolate_net {
                    unshare_user_and_net().map_err(std::io::Error::other)?;
                }

                // 2. Apply CPU and memory resource limits via setrlimit.
                if cpu_secs > 0 {
                    apply_rlimit_cpu(cpu_secs);
                }
                if let Some(mem) = mem_bytes {
                    apply_rlimit_as(mem);
                }

                // 3. Landlock filesystem restriction (when kernel LSM is active).
                if use_landlock {
                    let _ = apply_landlock(&read_only, &read_write);
                }

                // 4. Seccomp-BPF syscall filter + PR_SET_NO_NEW_PRIVS.
                if use_seccomp {
                    apply_seccomp(profile).map_err(std::io::Error::other)?;
                }

                Ok(())
            });
        }

        let output = cmd
            .output()
            .map_err(|e| SandboxError::Provisioner(format!("spawn {}: {e}", spec.command)))?;

        Ok(ExecOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            enforced,
        })
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (spec, workdir);
        Err(SandboxError::Unsupported(
            "LinuxIsolationProvisioner is only available on Linux".into(),
        ))
    }
}

/// `SandboxProvisioner` backed by real Linux kernel isolation.
pub struct LinuxIsolationProvisioner {
    next: RefCell<u64>,
    statuses: RefCell<HashMap<String, SandboxStatus>>,
    outputs: RefCell<HashMap<String, ExecOutput>>,
}

impl Default for LinuxIsolationProvisioner {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxIsolationProvisioner {
    pub fn new() -> Self {
        Self {
            next: RefCell::new(1),
            statuses: RefCell::new(HashMap::new()),
            outputs: RefCell::new(HashMap::new()),
        }
    }

    pub fn last_output(&self, handle: &SandboxHandle) -> Option<ExecOutput> {
        self.outputs.borrow().get(&handle.id).cloned()
    }
}

impl SandboxProvisioner for LinuxIsolationProvisioner {
    fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, SandboxError> {
        let mut next = self.next.borrow_mut();
        let id = format!("linux_sandbox_{}", *next);
        *next += 1;

        let output = exec_isolated(&spec, None)?;
        let status = SandboxStatus::Exited {
            code: output.exit_code,
        };
        self.statuses.borrow_mut().insert(id.clone(), status);
        self.outputs.borrow_mut().insert(id.clone(), output);
        Ok(SandboxHandle { id })
    }

    fn destroy(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.statuses
            .borrow_mut()
            .remove(&handle.id)
            .ok_or_else(|| SandboxError::NotFound(handle.id.clone()))?;
        self.outputs.borrow_mut().remove(&handle.id);
        Ok(())
    }

    fn status(&self, handle: &SandboxHandle) -> Result<SandboxStatus, SandboxError> {
        self.statuses
            .borrow()
            .get(&handle.id)
            .cloned()
            .ok_or_else(|| SandboxError::NotFound(handle.id.clone()))
    }
}

#[cfg(target_os = "linux")]
fn probe_namespaces() -> (bool, bool) {
    let user_ok = Command::new("unshare")
        .args(["--user", "--map-root-user", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let net_ok = user_ok
        && Command::new("unshare")
            .args(["--user", "--map-root-user", "--net", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    (user_ok, net_ok)
}

#[cfg(not(target_os = "linux"))]
fn probe_namespaces() -> (bool, bool) {
    (false, false)
}

#[cfg(target_os = "linux")]
fn unshare_user_and_net() -> Result<(), String> {
    const CLONE_NEWUSER: i32 = 0x1000_0000;
    const CLONE_NEWNET: i32 = 0x4000_0000;

    extern "C" {
        fn unshare(flags: i32) -> i32;
        fn getuid() -> u32;
        fn getgid() -> u32;
    }

    let uid = unsafe { getuid() };
    let gid = unsafe { getgid() };

    let rc = unsafe { unshare(CLONE_NEWUSER | CLONE_NEWNET) };
    if rc != 0 {
        return Err(format!(
            "unshare(CLONE_NEWUSER|CLONE_NEWNET) failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    // Map current uid/gid inside the new user namespace (never ambient host root).
    let _ = std::fs::write("/proc/self/setgroups", "deny\n");
    let _ = std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1\n"));
    let _ = std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1\n"));
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_rlimit_cpu(secs: u64) {
    #[repr(C)]
    struct Rlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_CPU: i32 = 0;
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    let lim = Rlimit {
        rlim_cur: secs,
        rlim_max: secs,
    };
    unsafe {
        setrlimit(RLIMIT_CPU, &lim as *const Rlimit);
    }
}

#[cfg(target_os = "linux")]
fn apply_rlimit_as(bytes: u64) {
    #[repr(C)]
    struct Rlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_AS: i32 = 9;
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    let lim = Rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    unsafe {
        setrlimit(RLIMIT_AS, &lim as *const Rlimit);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::SandboxProfile;

    #[test]
    fn inspect_sandbox_blocks_file_writes_at_kernel_level() {
        let target =
            std::env::temp_dir().join(format!("tiaki-inspect-escape-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&target);

        let mut spec = SandboxSpec::new("agent:test@user:ada", SandboxProfile::Inspect, "/bin/sh");
        spec.args = vec!["-c".into(), format!("echo pwned > {}", target.display())];

        let out = exec_isolated(&spec, None).expect("exec inspect");
        assert_ne!(out.exit_code, 0, "inspect sandbox must fail when writing");
        assert!(
            !target.exists(),
            "kernel seccomp must prevent inspect sandbox from creating files"
        );
    }

    #[test]
    fn inspect_sandbox_allows_read_only_commands() {
        let mut spec = SandboxSpec::new("agent:test@user:ada", SandboxProfile::Inspect, "/bin/sh");
        spec.args = vec!["-c".into(), "echo hello-readonly".into()];

        let out = exec_isolated(&spec, None).expect("exec inspect read");
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "hello-readonly");
    }

    #[test]
    fn user_write_sandbox_allows_writing_and_isolates_network() {
        let target =
            std::env::temp_dir().join(format!("tiaki-user-write-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&target);

        let mut spec =
            SandboxSpec::new("agent:test@user:ada", SandboxProfile::UserWrite, "/bin/sh");
        spec.args = vec![
            "-c".into(),
            format!("echo ok > {} && cat {}", target.display(), target.display()),
        ];
        spec.limits.network = false;

        let out = exec_isolated(&spec, None).expect("exec user-write");
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "ok");
        let _ = std::fs::remove_file(&target);
    }
}
