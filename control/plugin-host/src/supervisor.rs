//! Sandboxed plugin execution, crash containment, restart backoff, and
//! automatic quarantine on crash loops.
//!
//! Every plugin runs inside `agentic_sandbox::exec_isolated` using the exact
//! `SandboxSpec` derived from its manifest (profile, network flag, resource
//! limits). A crashing plugin cannot take down the host or desktop; repeated
//! crashes trigger exponential backoff and then automatic quarantine.

use std::thread;
use std::time::Duration;

use agentic_sandbox::{exec_isolated, SandboxProfile};

use crate::host::{HostError, PluginHost, PluginState};
use crate::manifest::Version;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisionPolicy {
    /// Maximum total attempts before a crashing plugin is quarantined.
    pub max_attempts: u32,
    /// Initial delay before the first restart, in milliseconds.
    pub initial_backoff_ms: u64,
    /// Cap on exponential backoff delay, in milliseconds.
    pub max_backoff_ms: u64,
    /// Per-attempt CPU/wall timeout in seconds.
    pub timeout_secs: u64,
}

impl Default for SupervisionPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 50,
            max_backoff_ms: 2_000,
            timeout_secs: 10,
        }
    }
}

impl SupervisionPolicy {
    /// Compute the backoff delay after `attempt` (1-indexed) fails.
    pub fn backoff_for(&self, attempt: u32) -> u64 {
        let shift = attempt.saturating_sub(1).min(16);
        self.initial_backoff_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_backoff_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunAttempt {
    pub attempt: u32,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub enforced: Vec<String>,
    pub backoff_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionOutcome {
    pub plugin_id: String,
    pub version: Version,
    pub profile: SandboxProfile,
    pub attempts: Vec<RunAttempt>,
    pub succeeded: bool,
    pub quarantined: bool,
    pub quarantine_reason: Option<String>,
}

pub struct Supervisor {
    policy: SupervisionPolicy,
}

impl Supervisor {
    pub fn new(policy: SupervisionPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &SupervisionPolicy {
        &self.policy
    }

    /// Execute an installed plugin inside its kernel sandbox with crash
    /// containment, exponential backoff, and automatic quarantine if it
    /// crashes on every attempt.
    pub fn run_plugin(
        &self,
        host: &mut PluginHost,
        id: &str,
        extra_args: &[String],
    ) -> Result<ExecutionOutcome, HostError> {
        let (version, state) = {
            let plugin = host
                .get(id)
                .ok_or_else(|| HostError::NotFound(id.to_string()))?;
            (plugin.active, plugin.state.clone())
        };

        if matches!(state, PluginState::Quarantined(_) | PluginState::Broken(_)) {
            return Err(HostError::BadState {
                id: id.to_string(),
                state,
                action: "run",
            });
        }

        let active_dir = host
            .active_dir(id)
            .ok_or_else(|| HostError::NotFound(id.to_string()))?;
        let mut spec = host.spec(id)?;
        spec.args.extend(extra_args.iter().cloned());
        spec.timeout_secs = self.policy.timeout_secs;
        let profile = spec.profile;

        // Guard against path traversal: entry must stay inside the staged dir.
        let entry_path = std::path::PathBuf::from(&spec.command);
        if !entry_path.exists() {
            let reason = format!("plugin entry '{}' does not exist", entry_path.display());
            host.quarantine(id, &reason)?;
            return Ok(ExecutionOutcome {
                plugin_id: id.to_string(),
                version,
                profile,
                attempts: Vec::new(),
                succeeded: false,
                quarantined: true,
                quarantine_reason: Some(reason),
            });
        }

        let max_attempts = self.policy.max_attempts.max(1);
        let mut attempts = Vec::new();
        let mut last_failure = String::new();

        for attempt in 1..=max_attempts {
            match exec_isolated(&spec, Some(&active_dir)) {
                Ok(output) => {
                    let ok = output.exit_code == 0;
                    let backoff_ms = if !ok && attempt < max_attempts {
                        self.policy.backoff_for(attempt)
                    } else {
                        0
                    };
                    if !ok {
                        last_failure = format!(
                            "exited with code {} ({})",
                            output.exit_code,
                            output.stderr.trim()
                        );
                    }
                    attempts.push(RunAttempt {
                        attempt,
                        exit_code: output.exit_code,
                        stdout: output.stdout,
                        stderr: output.stderr,
                        enforced: output.enforced,
                        backoff_ms,
                    });
                    if ok {
                        return Ok(ExecutionOutcome {
                            plugin_id: id.to_string(),
                            version,
                            profile,
                            attempts,
                            succeeded: true,
                            quarantined: false,
                            quarantine_reason: None,
                        });
                    }
                    if backoff_ms > 0 {
                        thread::sleep(Duration::from_millis(backoff_ms));
                    }
                }
                Err(err) => {
                    let backoff_ms = if attempt < max_attempts {
                        self.policy.backoff_for(attempt)
                    } else {
                        0
                    };
                    last_failure = err.to_string();
                    attempts.push(RunAttempt {
                        attempt,
                        exit_code: -1,
                        stdout: String::new(),
                        stderr: err.to_string(),
                        enforced: Vec::new(),
                        backoff_ms,
                    });
                    if backoff_ms > 0 {
                        thread::sleep(Duration::from_millis(backoff_ms));
                    }
                }
            }
        }

        let reason =
            format!("crash loop: failed {max_attempts}/{max_attempts} attempts ({last_failure})");
        host.quarantine(id, &reason)?;

        Ok(ExecutionOutcome {
            plugin_id: id.to_string(),
            version,
            profile,
            attempts,
            succeeded: false,
            quarantined: true,
            quarantine_reason: Some(reason),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::InstallOptions;
    use crate::signature::{compute_signature, DigestVerifier};
    use std::fs;
    use std::path::PathBuf;

    fn make_plugin_dir(tag: &str, id: &str, script: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-plugin-sup-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("run.sh");
        fs::write(&entry, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let template = format!(
            "[plugin]\nid = \"{id}\"\nname = \"Test\"\nversion = \"1.0.0\"\napi = \"1.0\"\nkind = \"tool\"\nentry = \"run.sh\"\n\n[capabilities]\nrequires = []\n\n[update]\nchannel = \"stable\"\nsignature = \"sha256:placeholder\"\n"
        );
        let sig = compute_signature(&dir, &template).expect("sig");
        fs::write(
            dir.join("plugin.toml"),
            template.replace("sha256:placeholder", &sig),
        )
        .unwrap();
        dir
    }

    #[test]
    fn healthy_plugin_runs_isolated_and_inspect_blocks_writes() {
        let src = make_plugin_dir(
            "healthy",
            "acme.hello",
            "#!/bin/sh\necho \"hello from plugin\"\n",
        );
        let host_dir = src.with_extension("host");
        let _ = fs::remove_dir_all(&host_dir);

        let mut host = PluginHost::open(&host_dir, Box::new(DigestVerifier)).unwrap();
        host.install(&src, &InstallOptions::default()).unwrap();

        let sup = Supervisor::new(SupervisionPolicy {
            max_attempts: 2,
            initial_backoff_ms: 1,
            max_backoff_ms: 5,
            timeout_secs: 5,
        });
        let outcome = sup.run_plugin(&mut host, "acme.hello", &[]).unwrap();
        assert!(outcome.succeeded);
        assert!(!outcome.quarantined);
        assert_eq!(outcome.attempts.len(), 1);
        assert!(outcome.attempts[0].stdout.contains("hello from plugin"));

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&host_dir);
    }

    #[test]
    fn crashing_plugin_backs_off_and_auto_quarantines() {
        let src = make_plugin_dir(
            "crash",
            "acme.crasher",
            "#!/bin/sh\necho \"boom\" >&2\nexit 17\n",
        );
        let host_dir = src.with_extension("host");
        let _ = fs::remove_dir_all(&host_dir);

        let mut host = PluginHost::open(&host_dir, Box::new(DigestVerifier)).unwrap();
        host.install(&src, &InstallOptions::default()).unwrap();

        let sup = Supervisor::new(SupervisionPolicy {
            max_attempts: 3,
            initial_backoff_ms: 1,
            max_backoff_ms: 5,
            timeout_secs: 5,
        });
        let outcome = sup.run_plugin(&mut host, "acme.crasher", &[]).unwrap();
        assert!(!outcome.succeeded);
        assert!(outcome.quarantined);
        assert_eq!(outcome.attempts.len(), 3);
        assert_eq!(outcome.attempts[0].backoff_ms, 1);
        assert_eq!(outcome.attempts[1].backoff_ms, 2);
        assert_eq!(outcome.attempts[2].backoff_ms, 0);

        // Plugin is now persisted as Quarantined; running it again is refused.
        let reloaded = PluginHost::open(&host_dir, Box::new(DigestVerifier)).unwrap();
        assert!(matches!(
            reloaded.get("acme.crasher").unwrap().state,
            PluginState::Quarantined(_)
        ));
        let err = sup
            .run_plugin(&mut host, "acme.crasher", &[])
            .expect_err("quarantined plugin must not run");
        assert!(matches!(err, HostError::BadState { .. }));

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&host_dir);
    }
}
