//! `tiaki-init` — Tiaki OS PID 1 and recovery-core boot binary.
//!
//! When invoked as PID 1 (e.g. `/init` inside initramfs or `/sbin/init`), runs
//! the full recovery-core boot sequence: mounts virtual filesystems, mounts the
//! persistent state partition, evaluates the generation table watchdog,
//! verifies image digests and Ed25519 signatures, mounts the immutable rootfs
//! read-only with a writable overlay, runs boot health probes, commits or rolls
//! back automatically, and supervises the desktop session or rescue shell.
//!
//! Outside PID 1, also supports:
//! - `tiaki-init --verify <image-dir> --key <pubkey>`
//! - `tiaki-init --dry-run --state <dir> [--fail-health] [--rescue]`

use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

use agentic_core_boot::SignedBootChain;
use agentic_core_init::pid1::{
    mount_virtual_filesystems, run_boot_sequence, BootOutcome, KernelCmdline, LinuxSystemOps,
    Pid1Config, PowerAction, SystemOps,
};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    if let Some(pos) = args.iter().position(|a| a == "--verify") {
        return run_verify(&args[pos + 1..]);
    }

    let is_pid1 = std::process::id() == 1 || args.iter().any(|a| a == "--pid1");
    let dry_run = args.iter().any(|a| a == "--dry-run");

    let mut config = Pid1Config::default();
    if let Some(state) = flag_value(&args, "--state") {
        config.state_dir = PathBuf::from(state);
    }
    if let Some(run_dir) = flag_value(&args, "--run-dir") {
        config.run_dir = PathBuf::from(run_dir);
    }
    if let Some(key) = flag_value(&args, "--key") {
        config.default_key_path = PathBuf::from(key);
    }
    if let Some(agentd) = flag_value(&args, "--agentd") {
        config.agentd_bin = PathBuf::from(agentd);
    }
    if dry_run || !is_pid1 {
        config.mount_virtual_fs = false;
    }

    let mut ops = LinuxSystemOps;
    if is_pid1 && !dry_run {
        // Mount /proc, /sys, /dev before reading /proc/cmdline!
        mount_virtual_filesystems(&config, &mut ops);
    }

    let mut cmdline = if is_pid1 {
        KernelCmdline::from_proc()
    } else {
        KernelCmdline::default()
    };
    if args.iter().any(|a| a == "--rescue") {
        cmdline.rescue = true;
    }
    if args.iter().any(|a| a == "--fail-health") {
        cmdline.fail_health = true;
    }
    if args.iter().any(|a| a == "--smoke") {
        cmdline.smoke = true;
    }

    let outcome = run_boot_sequence(&config, &cmdline, &mut ops);

    if !is_pid1 {
        return match outcome {
            BootOutcome::Healthy { .. } => ExitCode::SUCCESS,
            BootOutcome::RolledBack { .. } => ExitCode::from(2),
            BootOutcome::Rescue { .. } => ExitCode::from(3),
        };
    }

    // Real PID 1 post-boot handoff.
    match outcome {
        BootOutcome::Healthy { .. } => {
            if cmdline.smoke {
                ops.log("SMOKE TEST PASSED — powering off cleanly");
                let _ = ops.power(PowerAction::PowerOff);
                return ExitCode::SUCCESS;
            }
            if let Some(session_bin) = &config.session_bin {
                if session_bin.exists() {
                    ops.log(&format!("launching session {}", session_bin.display()));
                    let _ = Command::new(session_bin).spawn();
                }
            }
            reap_forever(&mut ops);
        }
        BootOutcome::RolledBack { from, to, reason } => {
            ops.log(&format!("rolled back {from} -> {to}: {reason}"));
            if cmdline.smoke {
                ops.log("SMOKE ROLLBACK VERIFIED — powering off cleanly");
                let _ = ops.power(PowerAction::PowerOff);
                return ExitCode::SUCCESS;
            }
            ops.log("rebooting into last-good generation...");
            let _ = ops.power(PowerAction::Reboot);
            reap_forever(&mut ops);
        }
        BootOutcome::Rescue { reason } => {
            ops.log(&format!("entering offline rescue console: {reason}"));
            if cmdline.smoke {
                ops.log("SMOKE RESCUE VERIFIED — powering off cleanly");
                let _ = ops.power(PowerAction::PowerOff);
                return ExitCode::SUCCESS;
            }
            spawn_rescue_shell(&config, &mut ops);
            let _ = ops.power(PowerAction::PowerOff);
        }
    }

    ExitCode::SUCCESS
}

fn run_verify(rest: &[String]) -> ExitCode {
    let Some(dir) = rest.first() else {
        eprintln!("usage: tiaki-init --verify <image-dir> --key <pubkey>");
        return ExitCode::FAILURE;
    };
    let Some(key) = flag_value(rest, "--key") else {
        eprintln!("--verify requires --key <pubkey>");
        return ExitCode::FAILURE;
    };
    match SignedBootChain::from_key_file(&PathBuf::from(key))
        .and_then(|chain| chain.verify_image(&PathBuf::from(dir)))
    {
        Ok(manifest) => {
            println!(
                "verified {} image '{}' ({}, key_id={})",
                manifest.kind.as_str(),
                manifest.label,
                manifest.payload_digest,
                manifest.key_id.as_deref().unwrap_or("unknown")
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("verification failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn spawn_rescue_shell(config: &Pid1Config, ops: &mut LinuxSystemOps) {
    let helper = PathBuf::from("/usr/local/bin/tiaki-rescue-shell");
    let program = if helper.exists() {
        &helper
    } else {
        &config.rescue_shell
    };
    ops.log(&format!("starting rescue shell: {}", program.display()));
    let _ = Command::new(program).status();
}

fn reap_forever(ops: &mut LinuxSystemOps) -> ! {
    ops.log("entering PID 1 supervision loop");
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        }
        const WNOHANG: i32 = 1;
        loop {
            let mut status = 0i32;
            loop {
                let reaped = unsafe { waitpid(-1, &mut status as *mut i32, WNOHANG) };
                if reaped <= 0 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
    #[cfg(not(target_os = "linux"))]
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

fn print_usage() {
    println!("tiaki-init — Tiaki OS PID 1 and recovery core");
    println!();
    println!("  tiaki-init                                    run as PID 1");
    println!("  tiaki-init --verify <dir> --key <pubkey>      verify signed image");
    println!("  tiaki-init --dry-run --state <dir> [flags]    test boot sequence");
    println!("             [--fail-health] [--rescue] [--key <pubkey>] [--agentd <bin>]");
}
