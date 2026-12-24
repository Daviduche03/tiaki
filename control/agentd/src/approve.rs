//! agentd command: Trusted-input approvals and device keys (ADR 0008).
//!
//! Only physical hardware input (attested by the compositor prompt) or a
//! provisioned trusted-device HMAC-SHA256 signature may approve guarded-mode
//! elevations. Synthetic input (`wtype`, `ydotool`, `uinput`, virtual
//! keyboards/pointers) is always rejected and logged.

use std::collections::BTreeMap;
use std::path::Path;

use agentic_core_log::{Impact, Status, Summary};
use agentic_json::Json;
use agentic_runtime_abi::{InputEvent, Trust};
use agentic_transaction::{AccessMode, Operation, SandboxClass};
use agentic_ui_compositor::{
    bus_name, probe_input_devices, ApprovalStore, PendingAction, PendingChallenge,
};

use crate::status::describe_impact;
use crate::{flag_value, now_nanos, now_secs, Global, Ledger};

pub(crate) fn approve_command(
    engine: &mut Ledger,
    global: &Global,
    home: &Path,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let sub = args.get(1).map(String::as_str).unwrap_or("list");
    match sub {
        "list" | "pending" => list_pending(home, args.iter().any(|a| a == "--json"))?,
        "probe" => probe_hardware_input(),
        "devices" => devices_command(home, &args[2..])?,
        "sign" => sign_command(home, &args[2..])?,
        "decide" => decide_command(engine, global, home, &args[2..])?,
        "help" | "-h" | "--help" => print_approve_usage(),
        other => {
            return Err(format!(
                "unknown approve subcommand '{other}' (use list, probe, devices, sign, decide)"
            )
            .into());
        }
    }
    Ok(())
}

fn list_pending(home: &Path, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let store = ApprovalStore::open(home)?;
    let now = now_secs();
    let pending = store.list_pending(now);

    if as_json {
        let items: Vec<Json> = pending.iter().map(challenge_summary_json).collect();
        println!("{}", Json::Array(items).render());
        return Ok(());
    }

    if pending.is_empty() {
        println!("no pending approvals");
        return Ok(());
    }

    for ch in &pending {
        let ttl = ch.expires_at.saturating_sub(now);
        println!(
            "{}  [{}]  {}  {}  (expires in {}s)",
            ch.id,
            ch.request.risk.as_str(),
            ch.request.principal,
            ch.request.label,
            ttl
        );
        println!(
            "  action: {}  reason: {}",
            ch.request.action, ch.request.reason
        );
        if let Some(txn) = &ch.transaction_id {
            println!("  txn:    {txn}");
        }
    }
    Ok(())
}

fn challenge_summary_json(ch: &PendingChallenge) -> Json {
    let mut map = BTreeMap::new();
    map.insert("id".into(), Json::String(ch.id.clone()));
    map.insert("nonce".into(), Json::String(ch.nonce.clone()));
    if let Some(txn) = &ch.transaction_id {
        map.insert("transaction_id".into(), Json::String(txn.clone()));
    }
    map.insert(
        "principal".into(),
        Json::String(ch.request.principal.clone()),
    );
    map.insert("label".into(), Json::String(ch.request.label.clone()));
    map.insert("action".into(), Json::String(ch.request.action.clone()));
    map.insert("risk".into(), Json::String(ch.request.risk.as_str().into()));
    map.insert("reason".into(), Json::String(ch.request.reason.clone()));
    map.insert("expires_at".into(), Json::Number(ch.expires_at as f64));
    Json::Object(map)
}

fn probe_hardware_input() {
    let devices = probe_input_devices();
    println!("input provenance probe (/sys/class/input):");
    if devices.is_empty() {
        println!("  no /sys/class/input/event* devices visible (headless VM or container)");
        println!("  physical approvals require a real hardware bus (USB/i8042/I2C/Bluetooth);");
        println!(
            "  on headless hosts, provision a trusted device: agentd approve devices add <name>"
        );
        return;
    }

    let physical_count = devices
        .iter()
        .filter(|d| d.trust == Trust::Physical)
        .count();
    let synthetic_count = devices.len() - physical_count;
    println!(
        "  found {} device(s): {} physical (trusted), {} synthetic (blocked)",
        devices.len(),
        physical_count,
        synthetic_count
    );
    for dev in &devices {
        println!(
            "  {}  [{:<9}]  bus={:<10}  name=\"{}\"  ({})",
            dev.dev_path.display(),
            dev.trust.as_str(),
            bus_name(dev.bus_type),
            dev.name,
            dev.reason
        );
    }
}

fn devices_command(home: &Path, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = ApprovalStore::open(home)?;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let devices = store.keyring().list_devices();
            if devices.is_empty() {
                println!("no trusted devices provisioned");
                println!("  add one with: agentd approve devices add <name>");
                return Ok(());
            }
            for dev in devices {
                let state = if dev.revoked { "revoked" } else { "active" };
                println!(
                    "{:<16}  {:<8}  fp={}  created={}",
                    dev.name, state, dev.fingerprint, dev.created_at
                );
            }
        }
        "add" => {
            let Some(name) = args.get(1) else {
                return Err("usage: agentd approve devices add <name>".into());
            };
            let dev = store.keyring_mut().provision_device(name, now_secs())?;
            println!("provisioned trusted device '{}'", dev.name);
            println!("  fingerprint: {}", dev.fingerprint);
            println!(
                "  stored in:   {}/approvals/devices.json (mode 0600)",
                home.display()
            );
        }
        "revoke" => {
            let Some(name) = args.get(1) else {
                return Err("usage: agentd approve devices revoke <name>".into());
            };
            if store.keyring_mut().revoke_device(name)? {
                println!("revoked trusted device '{name}'");
            } else {
                return Err(format!("unknown trusted device '{name}'").into());
            }
        }
        other => {
            return Err(
                format!("unknown devices subcommand '{other}' (use list, add, revoke)").into(),
            );
        }
    }
    Ok(())
}

fn sign_command(home: &Path, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let Some(challenge_id) = args.first() else {
        return Err(
            "usage: agentd approve sign <challenge-id> <allow|deny> --device <name>".into(),
        );
    };
    let Some(decision) = args.get(1) else {
        return Err(
            "usage: agentd approve sign <challenge-id> <allow|deny> --device <name>".into(),
        );
    };
    if decision != "allow" && decision != "deny" {
        return Err("decision must be 'allow' or 'deny'".into());
    }
    let Some(device) = flag_value(args, "--device") else {
        return Err("sign requires --device <name>".into());
    };

    let store = ApprovalStore::open(home)?;
    let ch = store
        .get(challenge_id)
        .ok_or_else(|| format!("unknown approval challenge '{challenge_id}'"))?;
    let token = store
        .keyring()
        .sign_for_device(device, &ch.id, &ch.nonce, decision)?;
    println!("{token}");
    Ok(())
}

fn decide_command(
    engine: &mut Ledger,
    global: &Global,
    home: &Path,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(challenge_id) = args.first() else {
        return Err(
            "usage: agentd approve decide <challenge-id> <allow|deny> --trust <physical|trusted-device|synthetic> [--device <name>] [--token <sig>] [--attestation <sig>]"
                .into(),
        );
    };
    let Some(decision) = args.get(1) else {
        return Err("decision must be 'allow' or 'deny'".into());
    };
    if decision != "allow" && decision != "deny" {
        return Err("decision must be 'allow' or 'deny'".into());
    }
    let trust_str = flag_value(args, "--trust").unwrap_or("synthetic");
    let trust = Trust::parse(trust_str).ok_or_else(|| {
        format!("unknown trust '{trust_str}'; use physical, trusted-device, or synthetic")
    })?;
    let device = flag_value(args, "--device");
    let token = flag_value(args, "--token");
    let attestation = flag_value(args, "--attestation");

    let now = now_secs();
    let event = match trust {
        Trust::Synthetic => InputEvent::synthetic(decision, now),
        Trust::Physical => {
            let mut ev = InputEvent::physical(decision, now);
            ev.device = device.map(str::to_string);
            ev
        }
        Trust::TrustedDevice => {
            let dev_name = device.ok_or("--trust trusted-device requires --device <name>")?;
            InputEvent::trusted_device(decision, now, dev_name)
        }
    };

    let mut store = ApprovalStore::open(home)?;
    match store.decide(challenge_id, &event, token, attestation, device, now) {
        Ok(outcome) => {
            if !outcome.approved {
                let txn_id = format!("appr_deny_{:x}", now_nanos());
                let _ = engine.record(
                    &outcome.challenge.request.principal,
                    AccessMode::Guarded,
                    SandboxClass::Inspect,
                    &txn_id,
                    "Human denied elevated action",
                    Summary::new(
                        format!(
                            "Denied {} ({}) via {}",
                            outcome.challenge.id,
                            outcome.challenge.request.label,
                            outcome.provenance
                        ),
                        format!("reason: {}", outcome.challenge.request.reason),
                        "trusted-input",
                        true,
                    ),
                    Impact::none(),
                    Status::Rejected,
                    vec![format!("approval.deny {}", outcome.challenge.id)],
                );
                println!("denied {} ({})", outcome.challenge.id, outcome.provenance);
                return Ok(());
            }

            // Approved by verified physical or trusted-device input: execute the
            // queued action and commit it on the ledger.
            match &outcome.challenge.action {
                PendingAction::StateSet {
                    path,
                    value,
                    intent,
                } => {
                    let txn_id = format!("txn_{:x}", now_nanos());
                    let approved_intent = format!(
                        "{intent} [approved {} via {}]",
                        outcome.challenge.id, outcome.provenance
                    );
                    let operations = vec![Operation::Set {
                        path: path.clone(),
                        value: value.clone(),
                    }];
                    match engine.apply(
                        &txn_id,
                        &outcome.challenge.request.principal,
                        AccessMode::Full,
                        &approved_intent,
                        operations,
                    ) {
                        Ok(transaction) => {
                            println!(
                                "approved {} ({}) -> committed {}",
                                outcome.challenge.id, outcome.provenance, transaction.id
                            );
                            println!("  {}", transaction.summary.one_line);
                            println!("  impact: {}", describe_impact(&transaction.impact));
                        }
                        Err(error) => {
                            println!(
                                "approved {} ({}), but apply failed: {}",
                                outcome.challenge.id, outcome.provenance, error.reason
                            );
                            std::process::exit(2);
                        }
                    }
                }
                PendingAction::ToolAction {
                    tool,
                    target,
                    detail,
                } => {
                    let txn_id = format!("appr_ok_{:x}", now_nanos());
                    let _ = engine.record(
                        &outcome.challenge.request.principal,
                        AccessMode::Full,
                        SandboxClass::UserWrite,
                        &txn_id,
                        "Human approved elevated action",
                        Summary::new(
                            format!(
                                "Approved {} ({} on {}) via {}",
                                outcome.challenge.id, tool, target, outcome.provenance
                            ),
                            detail.clone(),
                            "trusted-input",
                            true,
                        ),
                        Impact::none(),
                        Status::Committed,
                        vec![format!(
                            "approval.allow {} {tool} {target}",
                            outcome.challenge.id
                        )],
                    );
                    println!("approved {} ({})", outcome.challenge.id, outcome.provenance);
                }
            }
            Ok(())
        }
        Err(error) => {
            // Record every rejected/spoofed attempt on the ledger so tampering
            // attempts are always attributable (ADR 0008).
            let txn_id = format!("appr_rej_{:x}", now_nanos());
            let _ = engine.record(
                &global.principal,
                global.mode,
                SandboxClass::Inspect,
                &txn_id,
                "Rejected approval attempt",
                Summary::new(
                    format!(
                        "Rejected {} approval for {challenge_id}: {error}",
                        trust.as_str()
                    ),
                    format!("input trust: {}", trust.as_str()),
                    "trusted-input",
                    true,
                ),
                Impact::none(),
                Status::Rejected,
                vec![format!(
                    "approval.reject {challenge_id} ({})",
                    trust.as_str()
                )],
            );
            println!("approval rejected for {challenge_id}");
            println!("  reason: {error}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn print_approve_usage() {
    println!("agentd approve <command>");
    println!();
    println!("  list [--json]                     show actions waiting for your approval");
    println!("  probe                             inspect hardware vs synthetic input devices");
    println!("  devices [list|add <name>|revoke <name>]   manage trusted-device signing keys");
    println!("  sign <id> <allow|deny> --device <name>    sign a challenge with a trusted device");
    println!("  decide <id> <allow|deny> --trust <physical|trusted-device|synthetic> [...]");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_ledger;
    use agentic_runtime_abi::{ApprovalRequest, Risk};
    use agentic_transaction::StateStore;

    #[test]
    fn guarded_pending_approval_blocks_synthetic_and_commits_on_trusted_device() {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-approve-e2e-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut engine = open_ledger(&dir).expect("ledger");

        // Enqueue a pending state mutation as if `agentd apply` hit PendingApproval.
        let mut store = ApprovalStore::open(&dir).expect("store");
        store
            .keyring_mut()
            .provision_device("phone", 1_000)
            .expect("provision");
        let ch = store
            .enqueue(
                ApprovalRequest::new(
                    "user:ada",
                    "agentd",
                    "agentd",
                    "user/ada/theme",
                    "Set user/ada/theme = dark",
                    "state.write",
                    Risk::High,
                    "guarded mode requires approval",
                ),
                PendingAction::StateSet {
                    path: "user/ada/theme".into(),
                    value: "dark".into(),
                    intent: "Switch to dark theme".into(),
                },
                Some("txn_pending_1".into()),
                1_000,
                300,
            )
            .expect("enqueue");

        // Synthetic input must fail and leave the challenge pending.
        let syn_err = store
            .decide(
                &ch.id,
                &InputEvent::synthetic("allow", 1_001),
                None,
                None,
                None,
                1_001,
            )
            .expect_err("synthetic must fail");
        assert_eq!(syn_err, agentic_runtime_abi::ApprovalError::UntrustedInput);
        assert_eq!(store.list_pending(1_002).len(), 1);

        // Trusted device signs and approves -> commits to ledger.
        let token = store
            .keyring()
            .sign_for_device("phone", &ch.id, &ch.nonce, "allow")
            .expect("sign");
        let ev = InputEvent::trusted_device("allow", 1_005, "phone");
        let outcome = store
            .decide(&ch.id, &ev, Some(&token), None, None, 1_005)
            .expect("trusted device approves");
        assert!(outcome.approved);

        if let PendingAction::StateSet {
            path,
            value,
            intent,
        } = outcome.challenge.action
        {
            let txn = engine
                .apply(
                    "txn_approved_1",
                    &outcome.challenge.request.principal,
                    AccessMode::Full,
                    &format!(
                        "{intent} [approved {} via {}]",
                        outcome.challenge.id, outcome.provenance
                    ),
                    vec![Operation::Set { path, value }],
                )
                .expect("apply approved");
            assert_eq!(txn.status, Status::Committed);
        } else {
            panic!("expected StateSet");
        }

        assert_eq!(
            engine.store().get("user/ada/theme").as_deref(),
            Some("dark")
        );
        engine.log().verify().expect("ledger verifies");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
