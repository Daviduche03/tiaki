//! Compositor-owned trusted-input approval overlay (`tiaki-shell approve`).
//!
//! Runs on Wayland `Layer::Overlay` with `KeyboardMode::Exclusive` so no
//! background window or agent can intercept focus or spoof keystrokes.
//! Every button click or keypress is checked for synthetic/virtual device
//! provenance before the compositor signs a physical attestation and submits
//! the decision to `agentd approve decide` (ADR 0008).

use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use agentic_ui_compositor::{probe_input_devices, ApprovalStore};
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::{single, theme};

/// Stylesheets owned by this module, in cascade order.
pub const STYLE_SHEETS: &[&str] = &[include_str!("../css/approve.css")];

const SYNTHETIC_DEVICE_MARKERS: &[&str] = &[
    "uinput",
    "ydotool",
    "dotool",
    "wtype",
    "xdotool",
    "virtual",
    "wayvnc",
    "synthetic",
];

fn tiaki_home() -> PathBuf {
    std::env::var("TIAKI_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/home/desktop".to_string());
            PathBuf::from(home).join(".tiaki")
        })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Check whether a GDK event looks synthetic (XSendEvent / virtual device name).
fn is_synthetic_gdk_event(event: Option<&gdk::Event>) -> Option<String> {
    let ev = event?;
    if ev.is_send_event() {
        return Some("synthetic send_event rejected".into());
    }
    if let Some(dev) = ev.device() {
        if let Some(name) = dev.name() {
            let lower = name.to_ascii_lowercase();
            for marker in SYNTHETIC_DEVICE_MARKERS {
                if lower.contains(marker) {
                    return Some(format!("virtual input device '{name}' rejected"));
                }
            }
        }
    }
    None
}

/// Resolve a verified physical hardware device path for attestation, or fall
/// back to the compositor prompt label when running under nested Wayland.
fn physical_device_label() -> String {
    probe_input_devices()
        .into_iter()
        .find(|d| d.trust.is_trusted())
        .map(|d| d.dev_path.display().to_string())
        .unwrap_or_else(|| "compositor-overlay".to_string())
}

fn submit_decision(
    home: &PathBuf,
    challenge_id: &str,
    nonce: &str,
    decision: &str,
    synthetic_reason: Option<String>,
) -> Result<(), String> {
    if let Some(reason) = synthetic_reason {
        // Log the rejected synthetic attempt on the ledger via agentd.
        let _ = Command::new("agentd")
            .env("TIAKI_HOME", home)
            .args([
                "approve",
                "decide",
                challenge_id,
                decision,
                "--trust",
                "synthetic",
            ])
            .status();
        return Err(reason);
    }

    let store = ApprovalStore::open(home)?;
    let dev = physical_device_label();
    let attestation = store
        .keyring()
        .attest_physical(challenge_id, nonce, decision, &dev);

    let output = Command::new("agentd")
        .env("TIAKI_HOME", home)
        .args([
            "approve",
            "decide",
            challenge_id,
            decision,
            "--trust",
            "physical",
            "--device",
            &dev,
            "--attestation",
            &attestation,
        ])
        .output()
        .map_err(|e| format!("failed to run agentd: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        Err(format!(
            "approval failed: {} {}",
            stdout.trim(),
            stderr.trim()
        ))
    }
}

pub fn run() {
    let Some(_instance) = single::Instance::acquire("tiaki-approve", "approve", false) else {
        return;
    };
    let home = tiaki_home();
    let pending = ApprovalStore::open(&home)
        .map(|s| s.list_pending(now_secs()))
        .unwrap_or_default();

    let window = theme::base_window("approve-scrim");
    theme::setup_layer(
        &window,
        "tiaki-approve",
        Layer::Overlay,
        KeyboardMode::Exclusive,
        0,
    );
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_anchor(edge, true);
    }

    let center = gtk::Box::new(gtk::Orientation::Vertical, 0);
    center.set_halign(gtk::Align::Center);
    center.set_valign(gtk::Align::Center);

    let modal = gtk::Box::new(gtk::Orientation::Vertical, 6);
    theme::class(&modal, "approve-modal");

    let kicker = gtk::Label::new(Some("TIAKI TRUSTED INPUT APPROVAL"));
    kicker.set_xalign(0.0);
    theme::class(&kicker, "approve-kicker");
    modal.pack_start(&kicker, false, false, 0);

    let warning = gtk::Label::new(None);
    warning.set_xalign(0.0);
    warning.set_line_wrap(true);
    theme::class(&warning, "approve-warning");
    warning.set_no_show_all(true);
    warning.hide();

    if let Some(ch) = pending.first().cloned() {
        let title = gtk::Label::new(Some(&ch.request.label));
        title.set_xalign(0.0);
        title.set_line_wrap(true);
        theme::class(&title, "approve-title");
        modal.pack_start(&title, false, false, 0);

        let meta_text = format!(
            "id={}  principal={}  risk={}  action={}",
            ch.id,
            ch.request.principal,
            ch.request.risk.as_str(),
            ch.request.action
        );
        let meta = gtk::Label::new(Some(&meta_text));
        meta.set_xalign(0.0);
        theme::class(&meta, "approve-meta");
        modal.pack_start(&meta, false, false, 0);

        let reason = gtk::Label::new(Some(&ch.request.reason));
        reason.set_xalign(0.0);
        reason.set_line_wrap(true);
        theme::class(&reason, "approve-reason");
        modal.pack_start(&reason, false, false, 0);
        modal.pack_start(&warning, false, false, 0);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        actions.set_halign(gtk::Align::End);

        let deny_btn = gtk::Button::with_label("Deny (Esc)");
        theme::class(&deny_btn, "approve-btn-deny");
        let allow_btn = gtk::Button::with_label("Approve (Enter)");
        theme::class(&allow_btn, "approve-btn-allow");

        actions.pack_start(&deny_btn, false, false, 0);
        actions.pack_start(&allow_btn, false, false, 0);
        modal.pack_start(&actions, false, false, 0);

        // Approve button
        {
            let home = home.clone();
            let id = ch.id.clone();
            let nonce = ch.nonce.clone();
            let warning = warning.clone();
            let win = window.clone();
            allow_btn.connect_clicked(move |_| {
                let synthetic = is_synthetic_gdk_event(gtk::current_event().as_ref());
                match submit_decision(&home, &id, &nonce, "allow", synthetic) {
                    Ok(()) => win.close(),
                    Err(msg) => {
                        warning.set_text(&msg);
                        warning.show();
                    }
                }
            });
        }

        // Deny button
        {
            let home = home.clone();
            let id = ch.id.clone();
            let nonce = ch.nonce.clone();
            let warning = warning.clone();
            let win = window.clone();
            deny_btn.connect_clicked(move |_| {
                let synthetic = is_synthetic_gdk_event(gtk::current_event().as_ref());
                match submit_decision(&home, &id, &nonce, "deny", synthetic) {
                    Ok(()) => win.close(),
                    Err(msg) => {
                        warning.set_text(&msg);
                        warning.show();
                    }
                }
            });
        }

        // Physical keyboard Enter / Escape
        {
            let home = home.clone();
            let id = ch.id.clone();
            let nonce = ch.nonce.clone();
            let warning = warning.clone();
            window.connect_key_press_event(move |win, key| {
                let decision = match key.keyval() {
                    gdk::keys::constants::Return | gdk::keys::constants::KP_Enter => Some("allow"),
                    gdk::keys::constants::Escape => Some("deny"),
                    _ => None,
                };
                if let Some(decision) = decision {
                    let ev: &gdk::Event = key;
                    let synthetic = is_synthetic_gdk_event(Some(ev));
                    match submit_decision(&home, &id, &nonce, decision, synthetic) {
                        Ok(()) => win.close(),
                        Err(msg) => {
                            warning.set_text(&msg);
                            warning.show();
                        }
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
    } else {
        let empty = gtk::Label::new(Some("No actions are waiting for approval."));
        empty.set_xalign(0.0);
        theme::class(&empty, "approve-reason");
        modal.pack_start(&empty, false, false, 0);

        let close_btn = gtk::Button::with_label("Close (Esc)");
        theme::class(&close_btn, "approve-btn-deny");
        let win = window.clone();
        close_btn.connect_clicked(move |_| win.close());
        modal.pack_start(&close_btn, false, false, 0);

        window.connect_key_press_event(|win, key| {
            if key.keyval() == gdk::keys::constants::Escape {
                win.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    center.pack_start(&modal, false, false, 0);
    window.add(&center);
    window.connect_destroy(|_| gtk::main_quit());
    window.show_all();
    gtk::main();
}
