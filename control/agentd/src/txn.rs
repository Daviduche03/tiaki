//! agentd command: Ledger transactions: check, apply, revert.
use crate::parse_invocation;
use crate::status::{describe_impact, print_report, status_label};
use crate::{now_nanos, Global, Ledger};
use agentic_core_log::Status;
use agentic_transaction::Operation;

pub(crate) fn check(
    engine: &Ledger,
    global: &Global,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let invocation = parse_invocation(args)?;
    let operations = vec![Operation::Set {
        path: invocation.path,
        value: invocation.value,
    }];
    let report = engine.check(
        &global.principal,
        global.mode,
        &invocation.intent,
        &operations,
    );
    print_report(&report);
    if !report.ok {
        std::process::exit(2);
    }
    Ok(())
}

pub(crate) fn apply(
    engine: &mut Ledger,
    global: &Global,
    home: &std::path::Path,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let invocation = parse_invocation(args)?;
    let operations = vec![Operation::Set {
        path: invocation.path.clone(),
        value: invocation.value.clone(),
    }];

    if invocation.dry_run {
        let report = engine.check(
            &global.principal,
            global.mode,
            &invocation.intent,
            &operations,
        );
        print_report(&report);
        if !report.ok {
            std::process::exit(2);
        }
        println!("dry run: no changes applied");
        return Ok(());
    }

    let id = format!("txn_{:x}", now_nanos());
    match engine.apply(
        &id,
        &global.principal,
        global.mode,
        &invocation.intent,
        operations,
    ) {
        Ok(transaction) => {
            println!("committed {}", transaction.id);
            println!("  {}", transaction.summary.one_line);
            println!("  impact: {}", describe_impact(&transaction.impact));
        }
        Err(error) => {
            let label = status_label(error.transaction.status);
            println!("{label} {}", error.transaction.id);
            println!("  {}", error.transaction.summary.one_line);
            println!("  reason: {}", error.reason);
            let code = match error.transaction.status {
                Status::PendingApproval => {
                    if let Ok(mut store) = agentic_ui_compositor::ApprovalStore::open(home) {
                        let req = agentic_runtime_abi::ApprovalRequest::new(
                            &global.principal,
                            "agentd",
                            "agentd",
                            &invocation.path,
                            format!("Set {} = {}", invocation.path, invocation.value),
                            "state.write",
                            agentic_runtime_abi::Risk::High,
                            &error.reason,
                        );
                        let action = agentic_ui_compositor::PendingAction::StateSet {
                            path: invocation.path.clone(),
                            value: invocation.value.clone(),
                            intent: invocation.intent.clone(),
                        };
                        if let Ok(ch) = store.enqueue(
                            req,
                            action,
                            Some(error.transaction.id.clone()),
                            crate::now_secs(),
                            agentic_ui_compositor::DEFAULT_TTL_SECS,
                        ) {
                            println!("  challenge: {}", ch.id);
                            println!(
                                "  approve via compositor prompt (tiaki-shell approve) or trusted device: agentd approve list"
                            );
                        }
                    }
                    3
                }
                _ => 2,
            };
            std::process::exit(code);
        }
    }

    Ok(())
}

pub(crate) fn revert(
    engine: &mut Ledger,
    global: &Global,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(id) = args.get(1) else {
        return Err("usage: agentd revert <transaction-id>".into());
    };

    match engine.revert(id, &global.principal, global.mode) {
        Ok(transaction) => {
            println!("reverted {}", id);
            println!("  {}", transaction.summary.one_line);
        }
        Err(error) => {
            println!("could not revert {id}");
            println!("  reason: {}", error.reason);
            std::process::exit(2);
        }
    }

    Ok(())
}
