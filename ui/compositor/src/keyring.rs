//! Trusted device key provisioning and compositor physical-input attestation.
//!
//! Two kinds of keys live in `<home>/approvals/` (all written `0600` on Unix):
//! - `compositor.key`: 32 random bytes shared only between the compositor /
//!   compositor-owned approval prompt and `agentd`. Proves that a `physical`
//!   approval really came from the compositor's hardware-input prompt and not
//!   from an agent calling `agentd` directly.
//! - `devices.json`: provisioned trusted-device keys (e.g. a user's phone or
//!   hardware token for remote/headless approvals), with creation timestamps
//!   and revocation flags.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use agentic_core_log::{digest, hex};
use agentic_json::{parse, Json};
use agentic_runtime_abi::{constant_time_eq, ApprovalError, DeviceKey};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedDevice {
    pub name: String,
    pub key_hex: String,
    pub fingerprint: String,
    pub created_at: u64,
    pub revoked: bool,
}

impl TrustedDevice {
    fn to_json(&self) -> Json {
        let mut map = BTreeMap::new();
        map.insert("name".into(), Json::String(self.name.clone()));
        map.insert("key_hex".into(), Json::String(self.key_hex.clone()));
        map.insert("fingerprint".into(), Json::String(self.fingerprint.clone()));
        map.insert("created_at".into(), Json::Number(self.created_at as f64));
        map.insert("revoked".into(), Json::Bool(self.revoked));
        Json::Object(map)
    }

    fn from_json(value: &Json) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            name: obj.get("name")?.as_str()?.to_string(),
            key_hex: obj.get("key_hex")?.as_str()?.to_string(),
            fingerprint: obj.get("fingerprint")?.as_str()?.to_string(),
            created_at: obj.get("created_at")?.as_f64()? as u64,
            revoked: obj.get("revoked")?.as_bool()?,
        })
    }

    pub fn device_key(&self) -> Option<DeviceKey> {
        if self.revoked {
            return None;
        }
        decode_hex_32(&self.key_hex).map(DeviceKey)
    }
}

pub struct DeviceKeyring {
    dir: PathBuf,
    compositor_key: DeviceKey,
    devices: BTreeMap<String, TrustedDevice>,
}

impl DeviceKeyring {
    /// Open (or initialize) the keyring under `dir`.
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("create approvals dir: {e}"))?;
        restrict_dir_0700(dir);

        let comp_path = dir.join("compositor.key");
        let compositor_key = if comp_path.exists() {
            let raw =
                fs::read_to_string(&comp_path).map_err(|e| format!("read compositor.key: {e}"))?;
            let bytes = decode_hex_32(raw.trim())
                .ok_or_else(|| "corrupt compositor.key (expected 64 hex chars)".to_string())?;
            DeviceKey(bytes)
        } else {
            let bytes = random_bytes_32()?;
            write_secret_file(&comp_path, &format!("{}\n", hex(&bytes)))?;
            DeviceKey(bytes)
        };

        let devices_path = dir.join("devices.json");
        let mut devices = BTreeMap::new();
        if devices_path.exists() {
            let raw =
                fs::read_to_string(&devices_path).map_err(|e| format!("read devices.json: {e}"))?;
            if !raw.trim().is_empty() {
                let parsed = parse(&raw).map_err(|e| format!("parse devices.json: {e}"))?;
                if let Some(arr) = parsed.as_array() {
                    for item in arr {
                        if let Some(rec) = TrustedDevice::from_json(item) {
                            devices.insert(rec.name.clone(), rec);
                        }
                    }
                }
            }
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            compositor_key,
            devices,
        })
    }

    /// Provision a new trusted device with a fresh 256-bit random key.
    pub fn provision_device(&mut self, name: &str, now: u64) -> Result<TrustedDevice, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("device name cannot be empty".into());
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("device name may only contain letters, digits, '-', '_', '.'".into());
        }
        if let Some(existing) = self.devices.get(name) {
            if !existing.revoked {
                return Err(format!(
                    "device '{name}' is already provisioned (revoke it first)"
                ));
            }
        }
        let bytes = random_bytes_32()?;
        let key_hex = hex(&bytes);
        let fingerprint = hex(&digest(&bytes))[..16].to_string();
        let record = TrustedDevice {
            name: name.to_string(),
            key_hex,
            fingerprint,
            created_at: now,
            revoked: false,
        };
        self.devices.insert(name.to_string(), record.clone());
        self.save_devices()?;
        Ok(record)
    }

    /// Revoke an existing trusted device so its tokens are no longer accepted.
    pub fn revoke_device(&mut self, name: &str) -> Result<bool, String> {
        let Some(rec) = self.devices.get_mut(name) else {
            return Ok(false);
        };
        rec.revoked = true;
        self.save_devices()?;
        Ok(true)
    }

    pub fn list_devices(&self) -> Vec<TrustedDevice> {
        self.devices.values().cloned().collect()
    }

    /// Sign a challenge decision with a provisioned (non-revoked) device key.
    pub fn sign_for_device(
        &self,
        device_name: &str,
        challenge_id: &str,
        nonce: &str,
        payload: &str,
    ) -> Result<String, String> {
        let rec = self
            .devices
            .get(device_name)
            .ok_or_else(|| format!("unknown trusted device '{device_name}'"))?;
        let key = rec
            .device_key()
            .ok_or_else(|| format!("trusted device '{device_name}' is revoked"))?;
        Ok(key.sign(&format!("{challenge_id}|{nonce}|{payload}")))
    }

    /// Verify a trusted-device HMAC-SHA256 token for a challenge.
    pub fn verify_device_token(
        &self,
        device_name: &str,
        challenge_id: &str,
        nonce: &str,
        payload: &str,
        token: &str,
    ) -> Result<(), ApprovalError> {
        let Some(rec) = self.devices.get(device_name) else {
            return Err(ApprovalError::InvalidToken);
        };
        let Some(key) = rec.device_key() else {
            return Err(ApprovalError::InvalidToken);
        };
        let expected = key.sign(&format!("{challenge_id}|{nonce}|{payload}"));
        if constant_time_eq(token, &expected) {
            Ok(())
        } else {
            Err(ApprovalError::InvalidToken)
        }
    }

    /// Produce a compositor-signed attestation proving a `physical` input event
    /// was captured by the compositor-owned prompt from a physical device.
    pub fn attest_physical(
        &self,
        challenge_id: &str,
        nonce: &str,
        payload: &str,
        device_path: &str,
    ) -> String {
        self.compositor_key.sign(&format!(
            "physical|{challenge_id}|{nonce}|{payload}|{device_path}"
        ))
    }

    /// Verify a compositor physical-input attestation.
    pub fn verify_physical_attestation(
        &self,
        challenge_id: &str,
        nonce: &str,
        payload: &str,
        device_path: &str,
        attestation: &str,
    ) -> Result<(), ApprovalError> {
        let expected = self.attest_physical(challenge_id, nonce, payload, device_path);
        if constant_time_eq(attestation, &expected) {
            Ok(())
        } else {
            Err(ApprovalError::InvalidToken)
        }
    }

    fn save_devices(&self) -> Result<(), String> {
        let items: Vec<Json> = self.devices.values().map(TrustedDevice::to_json).collect();
        let encoded = Json::Array(items).render();
        write_secret_file(&self.dir.join("devices.json"), &encoded)
    }
}

fn random_bytes_32() -> Result<[u8; 32], String> {
    let mut buf = [0u8; 32];
    let mut file = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    file.read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf)
}

fn decode_hex_32(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, chunk) in input.as_bytes().chunks_exact(2).enumerate() {
        let hi = from_hex_nibble(chunk[0])?;
        let lo = from_hex_nibble(chunk[1])?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn from_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn restrict_dir_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provision_sign_verify_and_revoke_device() {
        let dir = std::env::temp_dir().join(format!("tiaki-keyring-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut kr = DeviceKeyring::open(&dir).expect("open");

        let dev = kr.provision_device("phone", 1_000).expect("provision");
        assert_eq!(dev.name, "phone");
        assert_eq!(dev.key_hex.len(), 64);
        assert!(!dev.revoked);

        let token = kr
            .sign_for_device("phone", "appr_1", "nonce123", "allow")
            .expect("sign");
        assert!(kr
            .verify_device_token("phone", "appr_1", "nonce123", "allow", &token)
            .is_ok());
        assert_eq!(
            kr.verify_device_token("phone", "appr_1", "nonce123", "deny", &token),
            Err(ApprovalError::InvalidToken)
        );

        // Revoking immediately invalidates tokens.
        assert!(kr.revoke_device("phone").expect("revoke"));
        assert_eq!(
            kr.verify_device_token("phone", "appr_1", "nonce123", "allow", &token),
            Err(ApprovalError::InvalidToken)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn physical_attestation_verifies_and_rejects_forgery() {
        let dir = std::env::temp_dir().join(format!("tiaki-attest-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let kr = DeviceKeyring::open(&dir).expect("open");

        let att = kr.attest_physical("appr_1", "n1", "allow", "/dev/input/event3");
        assert!(kr
            .verify_physical_attestation("appr_1", "n1", "allow", "/dev/input/event3", &att)
            .is_ok());
        assert_eq!(
            kr.verify_physical_attestation("appr_1", "n1", "allow", "/dev/input/event3", "forged"),
            Err(ApprovalError::InvalidToken)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
