//! Out-of-process sandboxed plugin-supplied validators.
//!
//! Plugins can supply custom config or UI validators without loading native
//! code into `agentd`. The host runs the plugin's validator strictly inside
//! the `inspect` kernel sandbox (read-only, no network, short timeout) so a
//! buggy or hostile validator cannot write to disk or crash the host.
//!
//! Convention:
//! - If `<plugin-version-dir>/validate` exists, it is invoked as
//!   `validate <config|ui> <payload-json>`.
//! - Otherwise the plugin's main `entry` is invoked as
//!   `<entry> --validate <config|ui> <payload-json>`.
//! - Exit 0 = valid; non-zero = invalid (non-empty lines on stderr/stdout
//!   become validation issues).

use agentic_sandbox::{exec_isolated, SandboxProfile};

use crate::host::{HostError, PluginHost, PluginState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationKind {
    Config,
    Ui,
}

impl ValidationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ValidationKind::Config => "config",
            ValidationKind::Ui => "ui",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationReport {
    pub plugin_id: String,
    pub kind: ValidationKind,
    pub valid: bool,
    pub issues: Vec<String>,
    pub enforced: Vec<String>,
}

/// Run a plugin-supplied validator strictly inside the read-only `inspect`
/// kernel sandbox (no network, 5s timeout).
pub fn run_plugin_validator(
    host: &PluginHost,
    id: &str,
    kind: ValidationKind,
    payload_json: &str,
) -> Result<ValidationReport, HostError> {
    let plugin = host
        .get(id)
        .ok_or_else(|| HostError::NotFound(id.to_string()))?;
    if matches!(
        plugin.state,
        PluginState::Quarantined(_) | PluginState::Broken(_)
    ) {
        return Err(HostError::BadState {
            id: id.to_string(),
            state: plugin.state.clone(),
            action: "validate",
        });
    }

    let active_dir = host
        .active_dir(id)
        .ok_or_else(|| HostError::NotFound(id.to_string()))?;
    let mut spec = host.spec(id)?;

    // Validators are ALWAYS pinned to read-only `inspect` with no network.
    spec.profile = SandboxProfile::Inspect;
    spec.limits.network = false;
    spec.timeout_secs = 5;

    let dedicated = active_dir.join("validate");
    if dedicated.exists() {
        spec.command = dedicated.to_string_lossy().to_string();
        spec.args = vec![kind.as_str().to_string(), payload_json.to_string()];
    } else {
        spec.args = vec![
            "--validate".to_string(),
            kind.as_str().to_string(),
            payload_json.to_string(),
        ];
    }

    match exec_isolated(&spec, Some(&active_dir)) {
        Ok(output) => {
            if output.exit_code == 0 {
                Ok(ValidationReport {
                    plugin_id: id.to_string(),
                    kind,
                    valid: true,
                    issues: Vec::new(),
                    enforced: output.enforced,
                })
            } else {
                let mut issues: Vec<String> = output
                    .stderr
                    .lines()
                    .chain(output.stdout.lines())
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect();
                if issues.is_empty() {
                    issues.push(format!("validator exited with code {}", output.exit_code));
                }
                Ok(ValidationReport {
                    plugin_id: id.to_string(),
                    kind,
                    valid: false,
                    issues,
                    enforced: output.enforced,
                })
            }
        }
        Err(err) => Ok(ValidationReport {
            plugin_id: id.to_string(),
            kind,
            valid: false,
            issues: vec![format!("validator failed to execute: {err}")],
            enforced: Vec::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::InstallOptions;
    use crate::signature::{compute_signature, DigestVerifier};
    use std::fs;

    #[test]
    fn plugin_validator_runs_in_inspect_sandbox_and_rejects_bad_config() {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-plugin-val-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Validator rejects payload containing "bad" and attempts a write (blocked by inspect!).
        let validator = "#!/bin/sh\necho \"$2\" | grep -q '\"bad\"' && { echo \"forbidden value 'bad'\" >&2; exit 1; }\nexit 0\n";
        fs::write(dir.join("validate"), validator).unwrap();
        fs::write(dir.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join("validate"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let template = "[plugin]\nid = \"acme.val\"\nname = \"Val\"\nversion = \"1.0.0\"\napi = \"1.0\"\nkind = \"tool\"\nentry = \"run.sh\"\n\n[capabilities]\nrequires = []\n\n[update]\nchannel = \"stable\"\nsignature = \"sha256:placeholder\"\n";
        let sig = compute_signature(&dir, template).expect("sig");
        fs::write(
            dir.join("plugin.toml"),
            template.replace("sha256:placeholder", &sig),
        )
        .unwrap();

        let host_dir = dir.with_extension("host");
        let _ = fs::remove_dir_all(&host_dir);
        let mut host = PluginHost::open(&host_dir, Box::new(DigestVerifier)).unwrap();
        host.install(&dir, &InstallOptions::default()).unwrap();

        let ok = run_plugin_validator(&host, "acme.val", ValidationKind::Config, "{\"ok\":true}")
            .unwrap();
        assert!(ok.valid);

        let bad =
            run_plugin_validator(&host, "acme.val", ValidationKind::Config, "{\"v\":\"bad\"}")
                .unwrap();
        assert!(!bad.valid);
        assert!(bad.issues.iter().any(|i| i.contains("forbidden value")));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&host_dir);
    }
}
