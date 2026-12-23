//! Real Linux PID 1 boot sequence, immutable root + overlay mounting,
//! verified generation boot, health gating, watchdog rollback, and rescue mode.
//!
//! All kernel-facing operations go through [`SystemOps`] so the entire boot,
//! rollback, and rescue state machine is unit-testable on any host while
//! executing real Linux syscalls (`mount`, `sethostname`, `waitpid`, `sync`,
//! `reboot`) when running as PID 1.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use agentic_core_boot::{
    image_digest, ImageManifest, MeasuredBootLog, SignedBootChain, MANIFEST_FILENAME,
    TIAKI_GENERATION_PCR,
};
use agentic_core_rollback::{BootDecision, GenerationTable};
use agentic_json::Json;

use crate::SessionStore;

// Standard Linux mount flags (from <sys/mount.h>).
pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;

/// Parsed kernel command-line parameters (`tiaki.*`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KernelCmdline {
    pub root_device: Option<String>,
    pub state_device: Option<String>,
    pub generation: Option<String>,
    pub trusted_key: Option<PathBuf>,
    pub rescue: bool,
    pub fail_health: bool,
    pub smoke: bool,
    pub allow_kexec: bool,
    pub raw: String,
}

impl KernelCmdline {
    pub fn parse(cmdline: &str) -> Self {
        let mut parsed = Self {
            raw: cmdline.trim().to_string(),
            ..Default::default()
        };
        for token in cmdline.split_whitespace() {
            if let Some(val) = token.strip_prefix("tiaki.root=") {
                parsed.root_device = Some(val.to_string());
            } else if let Some(val) = token.strip_prefix("tiaki.state=") {
                parsed.state_device = Some(val.to_string());
            } else if let Some(val) = token.strip_prefix("tiaki.generation=") {
                parsed.generation = Some(val.to_string());
            } else if let Some(val) = token.strip_prefix("tiaki.key=") {
                parsed.trusted_key = Some(PathBuf::from(val));
            } else if token == "tiaki.rescue=1" || token == "tiaki.rescue" {
                parsed.rescue = true;
            } else if token == "tiaki.fail_health=1" || token == "tiaki.fail_health" {
                parsed.fail_health = true;
            } else if token == "tiaki.smoke=1" || token == "tiaki.smoke" {
                parsed.smoke = true;
            } else if token == "tiaki.kexec=1" || token == "tiaki.kexec" {
                parsed.allow_kexec = true;
            }
        }
        parsed
    }

    pub fn from_proc() -> Self {
        fs::read_to_string("/proc/cmdline")
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }
}

/// Configuration for the PID 1 boot runner.
#[derive(Clone, Debug)]
pub struct Pid1Config {
    pub state_dir: PathBuf,
    pub ro_mount: PathBuf,
    pub sysroot_mount: PathBuf,
    pub run_dir: PathBuf,
    pub default_key_path: PathBuf,
    pub agentd_bin: PathBuf,
    pub session_bin: Option<PathBuf>,
    pub rescue_shell: PathBuf,
    pub hostname: String,
    pub mount_virtual_fs: bool,
}

impl Default for Pid1Config {
    fn default() -> Self {
        Self {
            state_dir: PathBuf::from("/state"),
            ro_mount: PathBuf::from("/mnt/ro"),
            sysroot_mount: PathBuf::from("/mnt/sysroot"),
            run_dir: PathBuf::from("/run/tiaki"),
            default_key_path: PathBuf::from("/etc/tiaki/keys/release.pub"),
            agentd_bin: PathBuf::from("/usr/local/bin/agentd"),
            session_bin: Some(PathBuf::from("/usr/local/bin/tiaki-session")),
            rescue_shell: PathBuf::from("/bin/sh"),
            hostname: "tiaki".into(),
            mount_virtual_fs: true,
        }
    }
}

/// Outcome of a PID 1 boot sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootOutcome {
    Healthy {
        generation: String,
        boot_id: String,
        committed: bool,
        verified_signature: bool,
        overlay_mounted: bool,
    },
    RolledBack {
        from: String,
        to: String,
        reason: String,
    },
    Rescue {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Reboot,
    PowerOff,
}

/// Abstraction over OS/kernel syscalls used by PID 1.
pub trait SystemOps {
    fn mount(
        &mut self,
        source: &str,
        target: &Path,
        fstype: &str,
        flags: u64,
        data: Option<&str>,
    ) -> Result<(), String>;
    fn set_hostname(&mut self, name: &str) -> Result<(), String>;
    fn run_command(
        &mut self,
        program: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<i32, String>;
    fn log(&mut self, line: &str);
    fn sync(&mut self);
    fn power(&mut self, action: PowerAction) -> Result<(), String>;
}

/// Real Linux PID 1 system operations using libc syscalls.
pub struct LinuxSystemOps;

impl SystemOps for LinuxSystemOps {
    fn mount(
        &mut self,
        source: &str,
        target: &Path,
        fstype: &str,
        flags: u64,
        data: Option<&str>,
    ) -> Result<(), String> {
        fs::create_dir_all(target).map_err(|e| format!("mkdir {}: {e}", target.display()))?;
        #[cfg(target_os = "linux")]
        {
            use std::ffi::CString;
            extern "C" {
                fn mount(
                    source: *const i8,
                    target: *const i8,
                    filesystemtype: *const i8,
                    mountflags: u64,
                    data: *const std::ffi::c_void,
                ) -> i32;
            }
            let c_src = CString::new(source).map_err(|e| e.to_string())?;
            let c_tgt =
                CString::new(target.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
            let c_fs = CString::new(fstype).map_err(|e| e.to_string())?;
            let c_data = match data {
                Some(d) => Some(CString::new(d).map_err(|e| e.to_string())?),
                None => None,
            };
            let data_ptr = c_data
                .as_ref()
                .map(|c| c.as_ptr() as *const std::ffi::c_void)
                .unwrap_or(std::ptr::null());
            let rc = unsafe {
                mount(
                    c_src.as_ptr(),
                    c_tgt.as_ptr(),
                    c_fs.as_ptr(),
                    flags,
                    data_ptr,
                )
            };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                // EBUSY (16) means already mounted; treat virtual fs remounts as ok.
                if err.raw_os_error() == Some(16) {
                    return Ok(());
                }
                return Err(format!(
                    "mount({source}, {}, {fstype}): {err}",
                    target.display()
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (source, fstype, flags, data);
            Err("mount(2) is only available on Linux".into())
        }
    }

    fn set_hostname(&mut self, name: &str) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            extern "C" {
                fn sethostname(name: *const i8, len: usize) -> i32;
            }
            let rc = unsafe { sethostname(name.as_ptr() as *const i8, name.len()) };
            if rc != 0 {
                return Err(format!("sethostname: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            Ok(())
        }
    }

    fn run_command(
        &mut self,
        program: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<i32, String> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let status = cmd
            .status()
            .map_err(|e| format!("exec {}: {e}", program.display()))?;
        Ok(status.code().unwrap_or(-1))
    }

    fn log(&mut self, line: &str) {
        println!("[tiaki-init] {line}");
    }

    fn sync(&mut self) {
        #[cfg(target_os = "linux")]
        {
            extern "C" {
                fn sync();
            }
            unsafe { sync() };
        }
    }

    fn power(&mut self, action: PowerAction) -> Result<(), String> {
        self.sync();
        #[cfg(target_os = "linux")]
        {
            extern "C" {
                fn reboot(cmd: i32) -> i32;
            }
            const LINUX_REBOOT_CMD_RESTART: i32 = 0x0123_4567;
            const LINUX_REBOOT_CMD_POWER_OFF: i32 = 0x4321_fedc;
            let cmd = match action {
                PowerAction::Reboot => LINUX_REBOOT_CMD_RESTART,
                PowerAction::PowerOff => LINUX_REBOOT_CMD_POWER_OFF,
            };
            let rc = unsafe { reboot(cmd) };
            if rc != 0 {
                return Err(format!(
                    "reboot({action:?}): {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = action;
            Ok(())
        }
    }
}

/// Mount standard Linux kernel virtual filesystems (`/proc`, `/sys`, `/dev`,
/// `/run`, `/tmp`) and set hostname. Safe to call multiple times (`EBUSY` is
/// treated as already mounted).
pub fn mount_virtual_filesystems(config: &Pid1Config, ops: &mut dyn SystemOps) {
    if !config.mount_virtual_fs {
        return;
    }
    for (src, tgt, fstype, flags) in [
        (
            "proc",
            Path::new("/proc"),
            "proc",
            MS_NOSUID | MS_NODEV | MS_NOEXEC,
        ),
        (
            "sysfs",
            Path::new("/sys"),
            "sysfs",
            MS_NOSUID | MS_NODEV | MS_NOEXEC,
        ),
        ("devtmpfs", Path::new("/dev"), "devtmpfs", MS_NOSUID),
        ("tmpfs", Path::new("/run"), "tmpfs", MS_NOSUID | MS_NODEV),
        ("tmpfs", Path::new("/tmp"), "tmpfs", MS_NOSUID | MS_NODEV),
    ] {
        if let Err(err) = ops.mount(src, tgt, fstype, flags, None) {
            ops.log(&format!("warning: {err}"));
        }
    }
    let _ = ops.set_hostname(&config.hostname);
}

/// Execute the complete Tiaki PID 1 boot sequence.
pub fn run_boot_sequence(
    config: &Pid1Config,
    cmdline: &KernelCmdline,
    ops: &mut dyn SystemOps,
) -> BootOutcome {
    ops.log("Tiaki OS PID 1 starting");

    // 1. Mount kernel virtual filesystems.
    mount_virtual_filesystems(config, ops);

    // 2. Mount persistent state partition if specified on kernel cmdline.
    if let Some(state_dev) = &cmdline.state_device {
        for _ in 0..30 {
            if Path::new(state_dev).exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        ops.log(&format!(
            "mounting state partition {state_dev} at {}",
            config.state_dir.display()
        ));
        if let Err(err) = ops.mount(state_dev, &config.state_dir, "ext4", 0, None) {
            ops.log(&format!(
                "state mount failed ({err}); falling back to rescue"
            ));
            return BootOutcome::Rescue {
                reason: format!("failed to mount state partition {state_dev}: {err}"),
            };
        }
    } else {
        let _ = fs::create_dir_all(&config.state_dir);
    }

    // 3. Explicit rescue boot requested via kernel cmdline.
    if cmdline.rescue {
        let reason = "explicit rescue mode requested via tiaki.rescue=1".to_string();
        ops.log(&format!("RESCUE MODE: {reason}"));
        write_boot_status(&config.run_dir, "rescue", None, None, &reason);
        return BootOutcome::Rescue { reason };
    }

    // 4. Load recovery core generation table and run watchdog.
    let table_path = config.state_dir.join("generations").join("table.json");
    let mut table = match GenerationTable::load(&table_path) {
        Ok(t) => t,
        Err(err) => {
            let reason = format!("corrupt generation table: {err}");
            ops.log(&format!("RESCUE MODE: {reason}"));
            write_boot_status(&config.run_dir, "rescue", None, None, &reason);
            return BootOutcome::Rescue { reason };
        }
    };

    let decision = table.record_boot(now_secs());
    // Persist the incremented attempt counter BEFORE booting the candidate so
    // a hard crash or power loss mid-boot still advances the watchdog.
    if let Err(err) = table.save(&table_path) {
        ops.log(&format!(
            "warning: could not persist generation table: {err}"
        ));
    }

    let (generation_id, attempt) = match decision {
        BootDecision::Proceed {
            generation,
            attempt,
        } => {
            ops.log(&format!(
                "watchdog: booting generation {generation} (attempt {attempt}/{})",
                table.max_attempts
            ));
            (generation, attempt)
        }
        BootDecision::Rollback { from, to, reason } => {
            ops.log(&format!("WATCHDOG ROLLBACK: {from} -> {to} ({reason})"));
            write_boot_status(
                &config.run_dir,
                "rollback",
                Some(&to),
                Some(&table.boot_id),
                &reason,
            );
            return BootOutcome::RolledBack { from, to, reason };
        }
        BootDecision::Rescue { reason } => {
            ops.log(&format!("RESCUE MODE: {reason}"));
            write_boot_status(
                &config.run_dir,
                "rescue",
                None,
                Some(&table.boot_id),
                &reason,
            );
            return BootOutcome::Rescue { reason };
        }
    };

    // 5. Verify generation digest & Ed25519 signature + record measured boot.
    let mut measured = MeasuredBootLog::probe();
    let Some(gen_entry) = table.generation(&generation_id).cloned() else {
        return rollback_or_rescue(
            &mut table,
            &table_path,
            &config.run_dir,
            ops,
            format!("generation '{generation_id}' missing from table"),
        );
    };

    let gen_dir = config.state_dir.join("generations").join(&gen_entry.image);
    let mut verified_signature = false;
    let mut manifest: Option<ImageManifest> = None;

    if gen_dir.is_dir() {
        match image_digest(&gen_dir) {
            Ok(actual) if actual == gen_entry.digest => {
                ops.log(&format!("verified generation digest {actual}"));
            }
            Ok(actual) => {
                return rollback_or_rescue(
                    &mut table,
                    &table_path,
                    &config.run_dir,
                    ops,
                    format!(
                        "digest mismatch for {generation_id}: expected {}, got {actual}",
                        gen_entry.digest
                    ),
                );
            }
            Err(err) => {
                return rollback_or_rescue(
                    &mut table,
                    &table_path,
                    &config.run_dir,
                    ops,
                    format!("could not hash generation {generation_id}: {err}"),
                );
            }
        }

        let key_path = cmdline
            .trusted_key
            .as_deref()
            .unwrap_or(&config.default_key_path);
        if key_path.exists() && gen_dir.join(MANIFEST_FILENAME).exists() {
            match SignedBootChain::from_key_file(key_path)
                .and_then(|chain| chain.verify_image(&gen_dir))
            {
                Ok(m) => {
                    ops.log(&format!(
                        "verified Ed25519 signature for '{}' (key_id={})",
                        m.label,
                        m.key_id.as_deref().unwrap_or("unknown")
                    ));
                    verified_signature = true;
                    manifest = Some(m);
                }
                Err(err) => {
                    return rollback_or_rescue(
                        &mut table,
                        &table_path,
                        &config.run_dir,
                        ops,
                        format!("signature verification failed: {err}"),
                    );
                }
            }
        }
    }

    measured.extend(
        TIAKI_GENERATION_PCR,
        format!("generation:{generation_id}"),
        gen_entry.digest.as_bytes(),
    );
    measured.extend(TIAKI_GENERATION_PCR, "cmdline", cmdline.raw.as_bytes());
    let _ = measured.save(&config.run_dir.join("measured-boot.json"));

    // 6. Mount immutable rootfs read-only + writable state overlay.
    let overlay_mounted =
        mount_immutable_root_and_overlay(config, &gen_dir, manifest.as_ref(), ops);

    // 7. Run boot health checks (agentd + ledger verify + session + injected failure).
    if let Err(reason) = run_boot_health_checks(config, cmdline, ops) {
        return rollback_or_rescue(&mut table, &table_path, &config.run_dir, ops, reason);
    }

    // 8. Health passed: clear watchdog counter & commit candidate if pending.
    let _ = table.mark_healthy();
    let committed = if table.candidate.is_some() {
        table.commit().is_ok()
    } else {
        false
    };
    if let Err(err) = table.save(&table_path) {
        ops.log(&format!("warning: could not save committed table: {err}"));
    }

    ops.log(&format!(
        "BOOT HEALTHY: generation={generation_id} boot_id={} attempt={attempt} committed={committed} signed={verified_signature} overlay={overlay_mounted}",
        table.boot_id
    ));
    write_boot_status(
        &config.run_dir,
        "healthy",
        Some(&generation_id),
        Some(&table.boot_id),
        "all boot health probes passed",
    );

    BootOutcome::Healthy {
        generation: generation_id,
        boot_id: table.boot_id,
        committed,
        verified_signature,
        overlay_mounted,
    }
}

fn mount_immutable_root_and_overlay(
    config: &Pid1Config,
    gen_dir: &Path,
    manifest: Option<&ImageManifest>,
    ops: &mut dyn SystemOps,
) -> bool {
    let rootfs_name = manifest
        .and_then(|m| m.rootfs.as_deref())
        .unwrap_or("rootfs.squashfs");
    let squashfs = gen_dir.join(rootfs_name);
    if !squashfs.is_file() {
        return false;
    }

    let upper = config.state_dir.join("overlay").join("upper");
    let work = config.state_dir.join("overlay").join("work");
    if fs::create_dir_all(&upper).is_err() || fs::create_dir_all(&work).is_err() {
        return false;
    }

    if let Err(err) = ops.mount(
        &squashfs.to_string_lossy(),
        &config.ro_mount,
        "squashfs",
        MS_RDONLY,
        None,
    ) {
        // File-backed squashfs needs a loop device; try /bin/mount -o ro,loop if present.
        let mount_bin = Path::new("/bin/mount");
        let sq_str = squashfs.to_string_lossy().to_string();
        let ro_str = config.ro_mount.to_string_lossy().to_string();
        let loop_ok = mount_bin.exists()
            && fs::create_dir_all(&config.ro_mount).is_ok()
            && matches!(
                ops.run_command(
                    mount_bin,
                    &["-t", "squashfs", "-o", "ro,loop", &sq_str, &ro_str],
                    &[],
                ),
                Ok(0)
            );
        if !loop_ok {
            ops.log(&format!("note: squashfs mount skipped ({err})"));
            return false;
        }
        ops.log(&format!(
            "mounted immutable squashfs (ro,loop) at {}",
            config.ro_mount.display()
        ));
    }

    let opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        config.ro_mount.display(),
        upper.display(),
        work.display()
    );
    let mut overlay_result = ops.mount("overlay", &config.sysroot_mount, "overlay", 0, Some(&opts));
    if overlay_result.is_err() {
        // overlayfs is a loadable module on many distro kernels. If the image
        // ships it, load it and try once more.
        let module = Path::new("/lib/modules/overlay.ko");
        let insmod = Path::new("/bin/insmod");
        if module.exists() && insmod.exists() {
            let module_str = module.to_string_lossy().to_string();
            if matches!(ops.run_command(insmod, &[&module_str], &[]), Ok(0)) {
                ops.log("loaded overlay kernel module");
                overlay_result =
                    ops.mount("overlay", &config.sysroot_mount, "overlay", 0, Some(&opts));
            }
        }
    }
    match overlay_result {
        Ok(()) => {
            ops.log(&format!(
                "mounted immutable rootfs (ro) + writable overlay at {}",
                config.sysroot_mount.display()
            ));
            true
        }
        Err(err) => {
            ops.log(&format!("note: overlayfs mount skipped ({err})"));
            false
        }
    }
}

fn run_boot_health_checks(
    config: &Pid1Config,
    cmdline: &KernelCmdline,
    ops: &mut dyn SystemOps,
) -> Result<(), String> {
    if cmdline.fail_health {
        return Err("injected boot health failure (tiaki.fail_health=1)".into());
    }

    // Check session snapshot parses cleanly if present.
    let session_path = config.state_dir.join("session").join("snapshot.json");
    if session_path.exists() {
        SessionStore::new(&session_path)
            .load()
            .map_err(|e| format!("session snapshot probe failed: {e}"))?;
    }

    // Check agentd is executable and ledger verifies cleanly.
    if config.agentd_bin.exists() {
        let state_str = config.state_dir.to_string_lossy().to_string();
        let code = ops.run_command(
            &config.agentd_bin,
            &["verify"],
            &[("TIAKI_HOME", &state_str)],
        )?;
        if code != 0 {
            return Err(format!("agentd ledger verification failed (exit {code})"));
        }
        ops.log("health probe: agentd verify ok");
    }

    Ok(())
}

fn rollback_or_rescue(
    table: &mut GenerationTable,
    table_path: &Path,
    run_dir: &Path,
    ops: &mut dyn SystemOps,
    reason: String,
) -> BootOutcome {
    let decision = table.rollback(reason);
    let _ = table.save(table_path);
    match decision {
        BootDecision::Rollback { from, to, reason } => {
            ops.log(&format!("AUTO ROLLBACK: {from} -> {to} ({reason})"));
            write_boot_status(
                run_dir,
                "rollback",
                Some(&to),
                Some(&table.boot_id),
                &reason,
            );
            BootOutcome::RolledBack { from, to, reason }
        }
        BootDecision::Rescue { reason } => {
            ops.log(&format!("RESCUE MODE: {reason}"));
            write_boot_status(run_dir, "rescue", None, Some(&table.boot_id), &reason);
            BootOutcome::Rescue { reason }
        }
        BootDecision::Proceed { generation, .. } => BootOutcome::Healthy {
            generation,
            boot_id: table.boot_id.clone(),
            committed: false,
            verified_signature: false,
            overlay_mounted: false,
        },
    }
}

fn write_boot_status(
    run_dir: &Path,
    status: &str,
    generation: Option<&str>,
    boot_id: Option<&str>,
    reason: &str,
) {
    let mut obj = BTreeMap::new();
    obj.insert("status".into(), Json::String(status.into()));
    if let Some(g) = generation {
        obj.insert("generation".into(), Json::String(g.into()));
    }
    if let Some(b) = boot_id {
        obj.insert("boot_id".into(), Json::String(b.into()));
    }
    obj.insert("reason".into(), Json::String(reason.into()));
    let _ = fs::create_dir_all(run_dir);
    let _ = fs::write(run_dir.join("boot-status.json"), Json::Object(obj).render());
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockOps {
        mounts: Vec<(String, PathBuf, String, u64)>,
        logs: Vec<String>,
        command_rc: i32,
    }

    impl SystemOps for MockOps {
        fn mount(
            &mut self,
            source: &str,
            target: &Path,
            fstype: &str,
            flags: u64,
            _data: Option<&str>,
        ) -> Result<(), String> {
            self.mounts
                .push((source.into(), target.to_path_buf(), fstype.into(), flags));
            Ok(())
        }

        fn set_hostname(&mut self, _name: &str) -> Result<(), String> {
            Ok(())
        }

        fn run_command(
            &mut self,
            _program: &Path,
            _args: &[&str],
            _env: &[(&str, &str)],
        ) -> Result<i32, String> {
            Ok(self.command_rc)
        }

        fn log(&mut self, line: &str) {
            self.logs.push(line.into());
        }

        fn sync(&mut self) {}

        fn power(&mut self, _action: PowerAction) -> Result<(), String> {
            Ok(())
        }
    }

    fn temp_state(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-pid1-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_kernel_cmdline() {
        let parsed = KernelCmdline::parse(
            "console=ttyS0 tiaki.state=/dev/vda2 tiaki.fail_health=1 tiaki.smoke=1 tiaki.key=/etc/k.pub",
        );
        assert_eq!(parsed.state_device.as_deref(), Some("/dev/vda2"));
        assert!(parsed.fail_health);
        assert!(parsed.smoke);
        assert!(!parsed.rescue);
        assert_eq!(parsed.trusted_key, Some(PathBuf::from("/etc/k.pub")));
    }

    #[test]
    fn healthy_boot_commits_candidate_and_mounts_overlay() {
        let state = temp_state("healthy");
        let gen_dir = state.join("generations").join("gen_1").join("image");
        fs::create_dir_all(&gen_dir).unwrap();
        fs::write(gen_dir.join("kernel"), b"vmlinuz").unwrap();
        fs::write(gen_dir.join("rootfs.squashfs"), b"squashfs").unwrap();
        let digest = image_digest(&gen_dir).unwrap();

        let mut table = GenerationTable::new();
        table.stage("gen_1", "v1", "gen_1/image", digest, 100);
        table.set_candidate("gen_1").unwrap();
        table
            .save(state.join("generations").join("table.json"))
            .unwrap();

        let config = Pid1Config {
            state_dir: state.clone(),
            ro_mount: state.join("ro"),
            sysroot_mount: state.join("sysroot"),
            run_dir: state.join("run"),
            default_key_path: state.join("missing.pub"),
            agentd_bin: state.join("missing-agentd"),
            mount_virtual_fs: false,
            ..Default::default()
        };
        let mut ops = MockOps::default();
        let outcome = run_boot_sequence(&config, &KernelCmdline::default(), &mut ops);

        match outcome {
            BootOutcome::Healthy {
                generation,
                committed,
                overlay_mounted,
                ..
            } => {
                assert_eq!(generation, "gen_1");
                assert!(committed);
                assert!(overlay_mounted);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        let reloaded = GenerationTable::load(state.join("generations").join("table.json")).unwrap();
        assert_eq!(reloaded.active.as_deref(), Some("gen_1"));
        assert_eq!(reloaded.candidate, None);
        assert!(ops
            .mounts
            .iter()
            .any(|(_, _, fs, f)| fs == "squashfs" && *f == MS_RDONLY));
        assert!(ops.mounts.iter().any(|(_, _, fs, _)| fs == "overlay"));

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn failed_health_rolls_back_to_last_good() {
        let state = temp_state("rollback");
        let gen1 = state.join("generations").join("gen_1").join("image");
        let gen2 = state.join("generations").join("gen_2").join("image");
        fs::create_dir_all(&gen1).unwrap();
        fs::create_dir_all(&gen2).unwrap();
        fs::write(gen1.join("kernel"), b"v1").unwrap();
        fs::write(gen2.join("kernel"), b"v2").unwrap();

        let mut table = GenerationTable::new();
        table.stage(
            "gen_1",
            "good",
            "gen_1/image",
            image_digest(&gen1).unwrap(),
            100,
        );
        table.set_candidate("gen_1").unwrap();
        table.record_boot(101);
        table.mark_healthy().unwrap();
        table.commit().unwrap();

        table.stage(
            "gen_2",
            "bad",
            "gen_2/image",
            image_digest(&gen2).unwrap(),
            200,
        );
        table.set_candidate("gen_2").unwrap();
        table
            .save(state.join("generations").join("table.json"))
            .unwrap();

        let config = Pid1Config {
            state_dir: state.clone(),
            run_dir: state.join("run"),
            default_key_path: state.join("missing.pub"),
            agentd_bin: state.join("missing-agentd"),
            mount_virtual_fs: false,
            ..Default::default()
        };
        let cmdline = KernelCmdline::parse("tiaki.fail_health=1");
        let mut ops = MockOps::default();
        let outcome = run_boot_sequence(&config, &cmdline, &mut ops);

        match outcome {
            BootOutcome::RolledBack { from, to, .. } => {
                assert_eq!(from, "gen_2");
                assert_eq!(to, "gen_1");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        let reloaded = GenerationTable::load(state.join("generations").join("table.json")).unwrap();
        assert_eq!(reloaded.active.as_deref(), Some("gen_1"));

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn explicit_rescue_enters_rescue_mode() {
        let state = temp_state("rescue");
        let config = Pid1Config {
            state_dir: state.clone(),
            run_dir: state.join("run"),
            mount_virtual_fs: false,
            ..Default::default()
        };
        let mut ops = MockOps::default();
        let outcome = run_boot_sequence(&config, &KernelCmdline::parse("tiaki.rescue=1"), &mut ops);
        assert!(matches!(outcome, BootOutcome::Rescue { .. }));
        let _ = fs::remove_dir_all(&state);
    }
}
