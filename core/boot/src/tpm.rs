//! Measured boot event log and TPM 2.0 PCR abstraction.
//!
//! Records SHA-256 measurements of the kernel, initrd, rootfs, cmdline, and
//! generation digest into a tamper-evident software PCR chain (persisted to
//! `/run/tiaki/measured-boot.json`) and detects whether a hardware TPM 2.0
//! device (`/dev/tpmrm0` / `/sys/class/tpm/tpm0`) is present.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use agentic_core_log::{digest, hex};
use agentic_json::Json;

/// Default PCR index used for Tiaki generation measurements (Linux IMA/user PCR).
pub const TIAKI_GENERATION_PCR: u32 = 11;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeasurementEvent {
    pub pcr: u32,
    pub label: String,
    pub event_digest: String,
    pub pcr_after: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeasuredBootLog {
    pub hardware_tpm: bool,
    pub tpm_device: Option<String>,
    pub pcrs: BTreeMap<u32, String>,
    pub events: Vec<MeasurementEvent>,
}

impl MeasuredBootLog {
    pub fn probe() -> Self {
        let (hardware_tpm, tpm_device) = detect_tpm_device();
        Self {
            hardware_tpm,
            tpm_device,
            pcrs: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    pub fn simulated() -> Self {
        Self {
            hardware_tpm: false,
            tpm_device: None,
            pcrs: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    /// Extend a PCR register using the standard TPM2 extend rule:
    /// `PCR_new = SHA-256(PCR_old || SHA-256(data))`.
    pub fn extend(&mut self, pcr: u32, label: impl Into<String>, data: &[u8]) -> MeasurementEvent {
        let data_hash = digest(data);
        let prev = self
            .pcrs
            .get(&pcr)
            .and_then(|s| s.strip_prefix("sha256:"))
            .and_then(|h| crate::ed25519::hex_decode(h).ok())
            .filter(|b| b.len() == 32)
            .unwrap_or_else(|| vec![0u8; 32]);

        let mut material = Vec::with_capacity(64);
        material.extend_from_slice(&prev);
        material.extend_from_slice(&data_hash);
        let next = digest(&material);

        let pcr_hex = format!("sha256:{}", hex(&next));
        let event = MeasurementEvent {
            pcr,
            label: label.into(),
            event_digest: format!("sha256:{}", hex(&data_hash)),
            pcr_after: pcr_hex.clone(),
        };
        self.pcrs.insert(pcr, pcr_hex);
        self.events.push(event.clone());
        event
    }

    pub fn pcr(&self, pcr: u32) -> Option<&str> {
        self.pcrs.get(&pcr).map(String::as_str)
    }

    pub fn to_json(&self) -> Json {
        let mut obj = BTreeMap::new();
        obj.insert("hardware_tpm".into(), Json::Bool(self.hardware_tpm));
        obj.insert(
            "tpm_device".into(),
            self.tpm_device
                .clone()
                .map(Json::String)
                .unwrap_or(Json::Null),
        );
        let pcrs = self
            .pcrs
            .iter()
            .map(|(k, v)| (k.to_string(), Json::String(v.clone())))
            .collect();
        obj.insert("pcrs".into(), Json::Object(pcrs));
        let events = self
            .events
            .iter()
            .map(|ev| {
                let mut e = BTreeMap::new();
                e.insert("pcr".into(), Json::Number(ev.pcr as f64));
                e.insert("label".into(), Json::String(ev.label.clone()));
                e.insert("event_digest".into(), Json::String(ev.event_digest.clone()));
                e.insert("pcr_after".into(), Json::String(ev.pcr_after.clone()));
                Json::Object(e)
            })
            .collect();
        obj.insert("events".into(), Json::Array(events));
        Json::Object(obj)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.to_json().render())
    }
}

fn detect_tpm_device() -> (bool, Option<String>) {
    for candidate in ["/dev/tpmrm0", "/dev/tpm0", "/sys/class/tpm/tpm0"] {
        if Path::new(candidate).exists() {
            return (true, Some(candidate.to_string()));
        }
    }
    (false, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcr_extend_is_order_dependent() {
        let mut a = MeasuredBootLog::simulated();
        a.extend(TIAKI_GENERATION_PCR, "kernel", b"vmlinuz");
        a.extend(TIAKI_GENERATION_PCR, "initrd", b"initramfs");

        let mut b = MeasuredBootLog::simulated();
        b.extend(TIAKI_GENERATION_PCR, "initrd", b"initramfs");
        b.extend(TIAKI_GENERATION_PCR, "kernel", b"vmlinuz");

        assert_ne!(a.pcr(TIAKI_GENERATION_PCR), b.pcr(TIAKI_GENERATION_PCR));
        assert_eq!(a.events.len(), 2);
    }
}
