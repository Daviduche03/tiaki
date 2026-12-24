//! Persistent pending-approval queue enforcing ADR 0008.
//!
//! Challenges live in `<home>/approvals/pending.json` so that:
//! - `agentd apply` (or MCP in guarded mode) can enqueue a pending elevation
//!   and exit with `pending-approval` + challenge id,
//! - the compositor-owned overlay (`tiaki-shell approve`) or a provisioned
//!   trusted device can inspect and answer it, and
//! - `agentd` can verify the input trust + cryptographic proof and commit
//!   the queued action on the ledger.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use agentic_core_log::{digest, hex};
use agentic_json::{parse, Json};
use agentic_runtime_abi::{ApprovalError, ApprovalRequest, InputEvent, Trust};

use crate::keyring::DeviceKeyring;

/// Default lifetime of an approval challenge (5 minutes).
pub const DEFAULT_TTL_SECS: u64 = 300;

/// What will be executed when a pending challenge is approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingAction {
    /// A guarded-mode `agentd apply <path> <value>` state mutation.
    StateSet {
        path: String,
        value: String,
        intent: String,
    },
    /// A generic tool or computer-use action awaiting consent.
    ToolAction {
        tool: String,
        target: String,
        detail: String,
    },
}

impl PendingAction {
    fn to_json(&self) -> Json {
        let mut map = BTreeMap::new();
        match self {
            PendingAction::StateSet {
                path,
                value,
                intent,
            } => {
                map.insert("kind".into(), Json::String("state_set".into()));
                map.insert("path".into(), Json::String(path.clone()));
                map.insert("value".into(), Json::String(value.clone()));
                map.insert("intent".into(), Json::String(intent.clone()));
            }
            PendingAction::ToolAction {
                tool,
                target,
                detail,
            } => {
                map.insert("kind".into(), Json::String("tool_action".into()));
                map.insert("tool".into(), Json::String(tool.clone()));
                map.insert("target".into(), Json::String(target.clone()));
                map.insert("detail".into(), Json::String(detail.clone()));
            }
        }
        Json::Object(map)
    }

    fn from_json(value: &Json) -> Option<Self> {
        let obj = value.as_object()?;
        match obj.get("kind")?.as_str()? {
            "state_set" => Some(PendingAction::StateSet {
                path: obj.get("path")?.as_str()?.to_string(),
                value: obj.get("value")?.as_str()?.to_string(),
                intent: obj.get("intent")?.as_str()?.to_string(),
            }),
            "tool_action" => Some(PendingAction::ToolAction {
                tool: obj.get("tool")?.as_str()?.to_string(),
                target: obj.get("target")?.as_str()?.to_string(),
                detail: obj.get("detail")?.as_str()?.to_string(),
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChallengeStatus {
    Pending,
    Approved,
    Denied,
}

impl ChallengeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ChallengeStatus::Pending => "pending",
            ChallengeStatus::Approved => "approved",
            ChallengeStatus::Denied => "denied",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(ChallengeStatus::Pending),
            "approved" => Some(ChallengeStatus::Approved),
            "denied" => Some(ChallengeStatus::Denied),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingChallenge {
    pub id: String,
    pub nonce: String,
    pub transaction_id: Option<String>,
    pub request: ApprovalRequest,
    pub action: PendingAction,
    pub created_at: u64,
    pub expires_at: u64,
    pub status: ChallengeStatus,
    pub decided_by: Option<String>,
}

impl PendingChallenge {
    fn to_json(&self) -> Json {
        let mut map = BTreeMap::new();
        map.insert("id".into(), Json::String(self.id.clone()));
        map.insert("nonce".into(), Json::String(self.nonce.clone()));
        if let Some(txn) = &self.transaction_id {
            map.insert("transaction_id".into(), Json::String(txn.clone()));
        }
        map.insert("request".into(), self.request.to_json());
        map.insert("action".into(), self.action.to_json());
        map.insert("created_at".into(), Json::Number(self.created_at as f64));
        map.insert("expires_at".into(), Json::Number(self.expires_at as f64));
        map.insert("status".into(), Json::String(self.status.as_str().into()));
        if let Some(by) = &self.decided_by {
            map.insert("decided_by".into(), Json::String(by.clone()));
        }
        Json::Object(map)
    }

    fn from_json(value: &Json) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            id: obj.get("id")?.as_str()?.to_string(),
            nonce: obj.get("nonce")?.as_str()?.to_string(),
            transaction_id: obj
                .get("transaction_id")
                .and_then(Json::as_str)
                .map(str::to_string),
            request: ApprovalRequest::from_json(obj.get("request")?).ok()?,
            action: PendingAction::from_json(obj.get("action")?)?,
            created_at: obj.get("created_at")?.as_f64()? as u64,
            expires_at: obj.get("expires_at")?.as_f64()? as u64,
            status: ChallengeStatus::parse(obj.get("status")?.as_str()?)?,
            decided_by: obj
                .get("decided_by")
                .and_then(Json::as_str)
                .map(str::to_string),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalOutcome {
    pub challenge: PendingChallenge,
    pub approved: bool,
    pub provenance: String,
}

pub struct ApprovalStore {
    dir: PathBuf,
    next: u64,
    challenges: BTreeMap<String, PendingChallenge>,
    keyring: DeviceKeyring,
}

impl ApprovalStore {
    /// Open (or create) the persistent approval store under `<home>/approvals/`.
    pub fn open(home: &Path) -> Result<Self, String> {
        let dir = home.join("approvals");
        let keyring = DeviceKeyring::open(&dir)?;

        let mut next = 1u64;
        let mut challenges = BTreeMap::new();
        let path = dir.join("pending.json");
        if path.exists() {
            let raw = fs::read_to_string(&path).map_err(|e| format!("read pending.json: {e}"))?;
            if !raw.trim().is_empty() {
                let parsed = parse(&raw).map_err(|e| format!("parse pending.json: {e}"))?;
                if let Some(obj) = parsed.as_object() {
                    if let Some(n) = obj.get("next").and_then(Json::as_f64) {
                        next = n.max(1.0) as u64;
                    }
                    if let Some(arr) = obj.get("challenges").and_then(Json::as_array) {
                        for item in arr {
                            if let Some(c) = PendingChallenge::from_json(item) {
                                challenges.insert(c.id.clone(), c);
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            dir,
            next,
            challenges,
            keyring,
        })
    }

    pub fn keyring(&self) -> &DeviceKeyring {
        &self.keyring
    }

    pub fn keyring_mut(&mut self) -> &mut DeviceKeyring {
        &mut self.keyring
    }

    /// Queue a new approval challenge and emit a shell notification so the top
    /// bar's approval chip lights up.
    pub fn enqueue(
        &mut self,
        mut request: ApprovalRequest,
        action: PendingAction,
        transaction_id: Option<String>,
        now: u64,
        ttl_secs: u64,
    ) -> Result<PendingChallenge, String> {
        let id = format!("appr_{}", self.next);
        self.next += 1;
        request.id = id.clone();

        let nonce = hex(&digest(
            format!(
                "{id}:{}:{}:{}:{now}",
                request.principal, request.node, request.action
            )
            .as_bytes(),
        ));
        let challenge = PendingChallenge {
            id: id.clone(),
            nonce,
            transaction_id,
            request: request.clone(),
            action,
            created_at: now,
            expires_at: now.saturating_add(ttl_secs),
            status: ChallengeStatus::Pending,
            decided_by: None,
        };
        self.challenges.insert(id.clone(), challenge.clone());
        self.save()?;
        write_approval_notice(&challenge);
        Ok(challenge)
    }

    pub fn get(&self, id: &str) -> Option<&PendingChallenge> {
        self.challenges.get(id)
    }

    /// All challenges currently pending and not yet expired.
    pub fn list_pending(&self, now: u64) -> Vec<PendingChallenge> {
        self.challenges
            .values()
            .filter(|c| c.status == ChallengeStatus::Pending && now < c.expires_at)
            .cloned()
            .collect()
    }

    /// Decide a challenge. Enforces ADR 0008:
    /// - `Trust::Synthetic` is ALWAYS rejected and never consumes the challenge.
    /// - `Trust::Physical` requires a valid compositor attestation (signed with
    ///   `compositor.key`) and a non-virtual device path.
    /// - `Trust::TrustedDevice` requires a valid HMAC-SHA256 token signed by a
    ///   provisioned, non-revoked device key in `devices.json`.
    pub fn decide(
        &mut self,
        challenge_id: &str,
        event: &InputEvent,
        token: Option<&str>,
        attestation: Option<&str>,
        device_path: Option<&str>,
        now: u64,
    ) -> Result<ApprovalOutcome, ApprovalError> {
        let (nonce, expires_at, status) = {
            let challenge = self
                .challenges
                .get(challenge_id)
                .ok_or(ApprovalError::UnknownChallenge)?;
            (
                challenge.nonce.clone(),
                challenge.expires_at,
                challenge.status,
            )
        };

        if status != ChallengeStatus::Pending {
            return Err(ApprovalError::AlreadyUsed);
        }
        if now >= expires_at {
            return Err(ApprovalError::Expired);
        }

        let provenance = match event.trust {
            Trust::Synthetic => return Err(ApprovalError::UntrustedInput),
            Trust::Physical => {
                let att = attestation.ok_or(ApprovalError::MissingToken)?;
                let dev = device_path
                    .or(event.device.as_deref())
                    .unwrap_or("compositor-prompt");
                let lower_dev = dev.to_ascii_lowercase();
                if lower_dev.contains("uinput")
                    || lower_dev.contains("virtual")
                    || lower_dev.contains("ydotool")
                    || lower_dev.contains("wtype")
                {
                    return Err(ApprovalError::UntrustedInput);
                }
                self.keyring.verify_physical_attestation(
                    challenge_id,
                    &nonce,
                    &event.payload,
                    dev,
                    att,
                )?;
                format!("physical:{dev}")
            }
            Trust::TrustedDevice => {
                let tok = token.ok_or(ApprovalError::MissingToken)?;
                let dev_name = event.device.as_deref().ok_or(ApprovalError::InvalidToken)?;
                self.keyring.verify_device_token(
                    dev_name,
                    challenge_id,
                    &nonce,
                    &event.payload,
                    tok,
                )?;
                format!("trusted-device:{dev_name}")
            }
        };

        let approved = event.approved();
        let challenge = self
            .challenges
            .get_mut(challenge_id)
            .ok_or(ApprovalError::UnknownChallenge)?;
        challenge.status = if approved {
            ChallengeStatus::Approved
        } else {
            ChallengeStatus::Denied
        };
        challenge.decided_by = Some(provenance.clone());
        let snapshot = challenge.clone();

        let _ = self.save();
        clear_approval_notice(challenge_id);

        Ok(ApprovalOutcome {
            challenge: snapshot,
            approved,
            provenance,
        })
    }

    fn save(&self) -> Result<(), String> {
        let mut root = BTreeMap::new();
        root.insert("next".into(), Json::Number(self.next as f64));
        root.insert(
            "challenges".into(),
            Json::Array(
                self.challenges
                    .values()
                    .map(PendingChallenge::to_json)
                    .collect(),
            ),
        );
        let encoded = Json::Object(root).render();
        fs::write(self.dir.join("pending.json"), encoded)
            .map_err(|e| format!("write pending.json: {e}"))
    }
}

fn notifications_dir() -> Option<PathBuf> {
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| format!("{h}/.local/state"))
        })?;
    Some(PathBuf::from(base).join("tiaki/notifications"))
}

fn write_approval_notice(challenge: &PendingChallenge) {
    let Some(dir) = notifications_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!(
        "{}-{}-approval.txt",
        challenge.created_at, challenge.id
    ));
    let body = format!(
        "Approval required ({})\n{} wants to {} ({})\nReason: {}\n",
        challenge.id,
        challenge.request.principal,
        challenge.request.label,
        challenge.request.action,
        challenge.request.reason,
    );
    let _ = fs::write(path, body);
}

fn clear_approval_notice(challenge_id: &str) {
    let Some(dir) = notifications_dir() else {
        return;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let needle = format!("-{challenge_id}-approval.txt");
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().ends_with(&needle) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentic_runtime_abi::Risk;

    fn sample_request() -> ApprovalRequest {
        ApprovalRequest::new(
            "agent:opencode@user:ada",
            "opencode",
            "agentd",
            "system/network/dns",
            "Set system/network/dns",
            "state.write",
            Risk::High,
            "guarded mode requires approval",
        )
    }

    fn sample_action() -> PendingAction {
        PendingAction::StateSet {
            path: "system/network/dns".into(),
            value: "1.1.1.1".into(),
            intent: "Switch DNS".into(),
        }
    }

    #[test]
    fn synthetic_and_unattested_physical_cannot_approve_and_do_not_consume() {
        let dir = std::env::temp_dir().join(format!("tiaki-store-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = ApprovalStore::open(&dir).expect("open");

        let ch = store
            .enqueue(
                sample_request(),
                sample_action(),
                Some("txn_1".into()),
                1_000,
                300,
            )
            .expect("enqueue");

        // 1. Synthetic input (wtype/ydotool) is rejected and does NOT consume.
        let err = store
            .decide(
                &ch.id,
                &InputEvent::synthetic("allow", 1_001),
                None,
                None,
                None,
                1_001,
            )
            .expect_err("synthetic must fail");
        assert_eq!(err, ApprovalError::UntrustedInput);
        assert_eq!(store.list_pending(1_002).len(), 1);

        // 2. Spoofed physical input without compositor attestation is rejected.
        let err = store
            .decide(
                &ch.id,
                &InputEvent::physical("allow", 1_002),
                None,
                None,
                None,
                1_002,
            )
            .expect_err("unattested physical must fail");
        assert_eq!(err, ApprovalError::MissingToken);
        assert_eq!(store.list_pending(1_003).len(), 1);

        // 3. Real compositor-attested physical input succeeds and consumes.
        let att = store
            .keyring()
            .attest_physical(&ch.id, &ch.nonce, "allow", "/dev/input/event0");
        let out = store
            .decide(
                &ch.id,
                &InputEvent::physical("allow", 1_003),
                None,
                Some(&att),
                Some("/dev/input/event0"),
                1_003,
            )
            .expect("attested physical approves");
        assert!(out.approved);
        assert_eq!(out.provenance, "physical:/dev/input/event0");
        assert!(store.list_pending(1_004).is_empty());

        // 4. Replay is rejected.
        let replay = store
            .decide(
                &ch.id,
                &InputEvent::physical("allow", 1_004),
                None,
                Some(&att),
                Some("/dev/input/event0"),
                1_004,
            )
            .expect_err("replay must fail");
        assert_eq!(replay, ApprovalError::AlreadyUsed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trusted_device_end_to_end_across_reopen() {
        let dir = std::env::temp_dir().join(format!("tiaki-store-dev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ch_id;
        let token;
        {
            let mut store = ApprovalStore::open(&dir).expect("open");
            store
                .keyring_mut()
                .provision_device("phone", 1_000)
                .expect("provision");
            let ch = store
                .enqueue(sample_request(), sample_action(), None, 1_000, 300)
                .expect("enqueue");
            ch_id = ch.id.clone();
            token = store
                .keyring()
                .sign_for_device("phone", &ch.id, &ch.nonce, "allow")
                .expect("sign");
        }

        // Re-open from disk (simulating a separate CLI/daemon invocation).
        let mut store = ApprovalStore::open(&dir).expect("reopen");
        let ev = InputEvent::trusted_device("allow", 1_010, "phone");
        let outcome = store
            .decide(&ch_id, &ev, Some(&token), None, None, 1_010)
            .expect("trusted device approves");
        assert!(outcome.approved);
        assert_eq!(outcome.provenance, "trusted-device:phone");

        let _ = fs::remove_dir_all(&dir);
    }
}
