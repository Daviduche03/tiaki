//! Plugin signature verification.
//!
//! The production design signs with ed25519. This milestone ships a pluggable
//! verifier ABI plus a content-digest verifier so the install path is real:
//! the signature covers the manifest (minus the signature line) and every
//! asset file, addressed by relative path.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agentic_core_log::{digest, hex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignatureStatus {
    Verified,
    /// Signature is present but this host cannot verify it (for example
    /// `ed25519:` before the ed25519 verifier lands).
    Unverified(String),
    Rejected(String),
}

impl SignatureStatus {
    pub fn is_verified(&self) -> bool {
        matches!(self, SignatureStatus::Verified)
    }
}

pub trait SignatureVerifier {
    fn verify(&self, root: &Path, manifest_text: &str, signature: &str) -> SignatureStatus;
}

/// Verifies `sha256:<hex>` signatures over the manifest and assets.
pub struct DigestVerifier;

impl SignatureVerifier for DigestVerifier {
    fn verify(&self, root: &Path, manifest_text: &str, signature: &str) -> SignatureStatus {
        let Some(expected) = signature.strip_prefix("sha256:") else {
            return SignatureStatus::Unverified(format!(
                "no verifier for signature scheme '{}'",
                scheme(signature)
            ));
        };
        match compute_signature(root, manifest_text) {
            Ok(actual) => {
                let actual = actual.strip_prefix("sha256:").unwrap_or(actual.as_str());
                if constant_time_eq(expected.as_bytes(), actual.as_bytes()) {
                    SignatureStatus::Verified
                } else {
                    SignatureStatus::Rejected(format!(
                        "digest mismatch: manifest says sha256:{expected}, assets hash to sha256:{actual}"
                    ))
                }
            }
            Err(error) => SignatureStatus::Rejected(format!("could not hash plugin: {error}")),
        }
    }
}

/// Verifies `ed25519:<128-hex>` signatures over the canonical plugin material
/// using one or more trusted Ed25519 public keys (RFC 8032, pure Rust from
/// `agentic-core-boot`).
pub struct Ed25519Verifier {
    keys: Vec<agentic_core_boot::ed25519::PublicKey>,
}

impl Ed25519Verifier {
    pub fn new(keys: Vec<agentic_core_boot::ed25519::PublicKey>) -> Self {
        Self { keys }
    }

    pub fn from_key_file(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let key = agentic_core_boot::ed25519::PublicKey::parse(&text)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        Ok(Self { keys: vec![key] })
    }
}

impl SignatureVerifier for Ed25519Verifier {
    fn verify(&self, root: &Path, manifest_text: &str, signature: &str) -> SignatureStatus {
        let Some(_) = signature.strip_prefix("ed25519:") else {
            return SignatureStatus::Rejected(format!(
                "expected ed25519:<hex> signature, got scheme '{}'",
                scheme(signature)
            ));
        };
        let parsed = match agentic_core_boot::ed25519::Signature::parse(signature) {
            Ok(sig) => sig,
            Err(err) => {
                return SignatureStatus::Rejected(format!("malformed ed25519 signature: {err}"));
            }
        };
        if self.keys.is_empty() {
            return SignatureStatus::Rejected("no trusted Ed25519 keys configured".into());
        }
        let material = match canonical_material(root, manifest_text) {
            Ok(bytes) => bytes,
            Err(err) => {
                return SignatureStatus::Rejected(format!("could not hash plugin: {err}"));
            }
        };
        if self.keys.iter().any(|key| key.verify(&material, &parsed)) {
            SignatureStatus::Verified
        } else {
            SignatureStatus::Rejected(
                "ed25519 signature did not verify against any trusted release key".into(),
            )
        }
    }
}

/// Accepts any non-empty signature as `Unverified`. Used only when the caller
/// explicitly allows unverified plugins.
pub struct PresenceVerifier;

impl SignatureVerifier for PresenceVerifier {
    fn verify(&self, _root: &Path, _manifest_text: &str, signature: &str) -> SignatureStatus {
        if signature.trim().is_empty() {
            SignatureStatus::Rejected("missing signature".into())
        } else {
            SignatureStatus::Unverified("signature not checked".into())
        }
    }
}

fn scheme(signature: &str) -> &str {
    signature.split(':').next().unwrap_or(signature)
}

/// Canonical bytes covered by both `sha256:` and `ed25519:` plugin signatures:
/// `plugin.toml` (minus the `[update] signature = ...` line), `\0`, then each
/// asset file sorted by relative path as `<relpath>\0<sha256-hex>\n`.
pub fn canonical_material(root: &Path, manifest_text: &str) -> io::Result<Vec<u8>> {
    let mut material = Vec::new();
    material.extend_from_slice(strip_signature(manifest_text).as_bytes());
    material.push(0);

    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    for (relative, path) in files {
        if relative == Path::new("plugin.toml") {
            continue;
        }
        let bytes = fs::read(&path)?;
        let relative = relative.to_string_lossy().replace('\\', "/");
        material.extend_from_slice(relative.as_bytes());
        material.push(0);
        material.extend_from_slice(hex(&digest(&bytes)).as_bytes());
        material.push(b'\n');
    }

    Ok(material)
}

/// Compute the canonical `sha256:<hex>` signature for a plugin directory.
pub fn compute_signature(root: &Path, manifest_text: &str) -> io::Result<String> {
    let material = canonical_material(root, manifest_text)?;
    Ok(format!("sha256:{}", hex(&digest(&material))))
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .map(|value| value.to_path_buf())
                .unwrap_or_else(|_| path.clone());
            out.push((relative, path));
        }
    }
    Ok(())
}

/// Drop the `signature = "..."` line from the `[update]` table so the
/// signature does not cover itself.
pub fn strip_signature(manifest_text: &str) -> String {
    let mut in_update = false;
    let mut out = String::new();
    for line in manifest_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[') {
            let name = rest.trim_end_matches(']').trim();
            in_update = name == "update";
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_update && trimmed.starts_with("signature") && trimmed.contains('=') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in a.iter().zip(b) {
        difference |= left ^ right;
    }
    difference == 0
}

impl fmt::Display for SignatureStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignatureStatus::Verified => write!(f, "verified"),
            SignatureStatus::Unverified(reason) => write!(f, "unverified ({reason})"),
            SignatureStatus::Rejected(reason) => write!(f, "rejected ({reason})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-signature-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ui")).unwrap();
        fs::write(dir.join("ui/tree.json"), "{\"id\":\"x\"}").unwrap();
        fs::write(dir.join("lib.so"), "binary").unwrap();
        dir
    }

    #[test]
    fn digest_round_trips() {
        let dir = sample_dir();
        let manifest = "[plugin]\nid = \"x.y\"\n\n[update]\nchannel = \"stable\"\nsignature = \"sha256:placeholder\"\n";
        let signature = compute_signature(&dir, manifest).expect("signature");
        let manifest = manifest.replace("sha256:placeholder", &signature);

        let status = DigestVerifier.verify(&dir, &manifest, &signature);
        assert_eq!(status, SignatureStatus::Verified);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampering_is_rejected() {
        let dir = sample_dir();
        let manifest = "[update]\nsignature = \"sha256:placeholder\"\n";
        let signature = compute_signature(&dir, manifest).expect("signature");
        let manifest = manifest.replace("sha256:placeholder", &signature);
        fs::write(dir.join("lib.so"), "tampered").unwrap();

        let status = DigestVerifier.verify(&dir, &manifest, &signature);
        assert!(matches!(status, SignatureStatus::Rejected(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signature_line_does_not_cover_itself() {
        let text = "[update]\nchannel = \"stable\"\nsignature = \"sha256:abc\"\n";
        let stripped = strip_signature(text);
        assert!(!stripped.contains("sha256:abc"));
        assert!(stripped.contains("channel"));
    }

    #[test]
    fn ed25519_verifies_and_rejects_tampering() {
        use std::process::Command;

        let dir = sample_dir();
        let key_dir = dir.with_extension("keys");
        let _ = fs::remove_dir_all(&key_dir);
        fs::create_dir_all(&key_dir).unwrap();
        let priv_pem = key_dir.join("priv.pem");
        let pub_pem = key_dir.join("pub.pem");

        let ok = Command::new("openssl")
            .args(["genpkey", "-algorithm", "ED25519", "-out"])
            .arg(&priv_pem)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = fs::remove_dir_all(&dir);
            let _ = fs::remove_dir_all(&key_dir);
            return;
        }
        assert!(Command::new("openssl")
            .args(["pkey", "-in"])
            .arg(&priv_pem)
            .args(["-pubout", "-out"])
            .arg(&pub_pem)
            .status()
            .unwrap()
            .success());

        let template =
            "[plugin]\nid = \"x.y\"\n\n[update]\nchannel = \"stable\"\nsignature = \"ed25519:placeholder\"\n";
        let mat_path = key_dir.join("material.bin");
        let sig_path = key_dir.join("material.sig");
        fs::write(&mat_path, canonical_material(&dir, template).unwrap()).unwrap();
        assert!(Command::new("openssl")
            .args(["pkeyutl", "-sign", "-inkey"])
            .arg(&priv_pem)
            .args(["-rawin", "-in"])
            .arg(&mat_path)
            .arg("-out")
            .arg(&sig_path)
            .status()
            .unwrap()
            .success());

        let sig_bytes = fs::read(&sig_path).unwrap();
        let sig_str = format!("ed25519:{}", hex(&sig_bytes));
        let manifest = template.replace("ed25519:placeholder", &sig_str);

        let verifier = Ed25519Verifier::from_key_file(&pub_pem).expect("load pubkey");
        assert_eq!(
            verifier.verify(&dir, &manifest, &sig_str),
            SignatureStatus::Verified
        );

        // Tampering with any asset must fail Ed25519 verification.
        fs::write(dir.join("lib.so"), "tampered").unwrap();
        assert!(matches!(
            verifier.verify(&dir, &manifest, &sig_str),
            SignatureStatus::Rejected(_)
        ));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&key_dir);
    }
}
