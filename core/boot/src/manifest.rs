//! Signed OS and rescue image manifests and verified boot chain.
//!
//! Every built Tiaki generation directory contains `manifest.json`, describing
//! the kernel, initrd, optional immutable rootfs, provenance metadata, content
//! digest (over all image files excluding `manifest.json` and `manifest.sig`),
//! and an optional Ed25519 signature over the canonical signing payload.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agentic_core_log::{digest, hex};
use agentic_json::Json;

use crate::ed25519::{PublicKey, Signature};
use crate::BootError;

pub const MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_FILENAME: &str = "manifest.json";
pub const SIGNATURE_FILENAME: &str = "manifest.sig";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Os,
    Rescue,
}

impl ImageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ImageKind::Os => "os",
            ImageKind::Rescue => "rescue",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "os" => Some(ImageKind::Os),
            "rescue" => Some(ImageKind::Rescue),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageManifest {
    pub version: u32,
    pub kind: ImageKind,
    pub label: String,
    pub arch: String,
    pub created_at: u64,
    pub git_commit: String,
    pub kernel: String,
    pub initrd: Option<String>,
    pub rootfs: Option<String>,
    pub cmdline: String,
    /// `sha256:<hex>` over all payload files (excluding `manifest.json` & `manifest.sig`).
    pub payload_digest: String,
    pub key_id: Option<String>,
    /// `ed25519:<128-hex-chars>` signature over `signing_payload()`.
    pub signature: Option<String>,
}

impl ImageManifest {
    /// Deterministic byte payload covered by the Ed25519 signature.
    ///
    /// Changing any field (kind, label, arch, paths, cmdline, or payload digest)
    /// invalidates the signature.
    pub fn signing_payload(&self) -> Vec<u8> {
        format!(
            "tiaki-image-v{}\nkind={}\nlabel={}\narch={}\ncreated_at={}\ngit_commit={}\nkernel={}\ninitrd={}\nrootfs={}\ncmdline={}\npayload_digest={}\n",
            self.version,
            self.kind.as_str(),
            self.label,
            self.arch,
            self.created_at,
            self.git_commit,
            self.kernel,
            self.initrd.as_deref().unwrap_or(""),
            self.rootfs.as_deref().unwrap_or(""),
            self.cmdline,
            self.payload_digest,
        )
        .into_bytes()
    }

    pub fn to_json(&self) -> Json {
        let mut obj = BTreeMap::new();
        obj.insert("version".into(), Json::Number(self.version as f64));
        obj.insert("kind".into(), Json::String(self.kind.as_str().into()));
        obj.insert("label".into(), Json::String(self.label.clone()));
        obj.insert("arch".into(), Json::String(self.arch.clone()));
        obj.insert("created_at".into(), Json::Number(self.created_at as f64));
        obj.insert("git_commit".into(), Json::String(self.git_commit.clone()));
        obj.insert("kernel".into(), Json::String(self.kernel.clone()));
        if let Some(initrd) = &self.initrd {
            obj.insert("initrd".into(), Json::String(initrd.clone()));
        }
        if let Some(rootfs) = &self.rootfs {
            obj.insert("rootfs".into(), Json::String(rootfs.clone()));
        }
        obj.insert("cmdline".into(), Json::String(self.cmdline.clone()));
        obj.insert(
            "payload_digest".into(),
            Json::String(self.payload_digest.clone()),
        );
        if let Some(key_id) = &self.key_id {
            obj.insert("key_id".into(), Json::String(key_id.clone()));
        }
        if let Some(signature) = &self.signature {
            obj.insert("signature".into(), Json::String(signature.clone()));
        }
        Json::Object(obj)
    }

    pub fn render(&self) -> String {
        self.to_json().render()
    }

    pub fn load(root: &Path) -> Result<Self, BootError> {
        let path = root.join(MANIFEST_FILENAME);
        let text = fs::read_to_string(&path).map_err(|e| {
            BootError::MissingImage(format!("could not read {}: {e}", path.display()))
        })?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, BootError> {
        let value = agentic_json::parse(text)
            .map_err(|e| BootError::InvalidSignature(format!("invalid manifest JSON: {e}")))?;
        let obj = value
            .as_object()
            .ok_or_else(|| BootError::InvalidSignature("manifest must be a JSON object".into()))?;

        let read_str = |key: &str| -> Result<String, BootError> {
            obj.get(key)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    BootError::InvalidSignature(format!("manifest missing string field '{key}'"))
                })
        };
        let opt_str = |key: &str| -> Option<String> {
            obj.get(key)
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };

        let version = obj
            .get("version")
            .and_then(Json::as_f64)
            .map(|v| v as u32)
            .unwrap_or(MANIFEST_VERSION);
        if version != MANIFEST_VERSION {
            return Err(BootError::InvalidSignature(format!(
                "unsupported manifest version {version}"
            )));
        }

        let kind_str = read_str("kind")?;
        let kind = ImageKind::parse(&kind_str).ok_or_else(|| {
            BootError::InvalidSignature(format!("unknown image kind '{kind_str}'"))
        })?;

        Ok(Self {
            version,
            kind,
            label: read_str("label")?,
            arch: opt_str("arch").unwrap_or_else(|| "x86_64".into()),
            created_at: obj
                .get("created_at")
                .and_then(Json::as_f64)
                .map(|v| v as u64)
                .unwrap_or(0),
            git_commit: opt_str("git_commit").unwrap_or_else(|| "unknown".into()),
            kernel: read_str("kernel")?,
            initrd: opt_str("initrd"),
            rootfs: opt_str("rootfs"),
            cmdline: opt_str("cmdline").unwrap_or_else(|| "quiet".into()),
            payload_digest: read_str("payload_digest")?,
            key_id: opt_str("key_id"),
            signature: opt_str("signature"),
        })
    }
}

/// Content digest of an image's payload files (excludes `manifest.json` and
/// `manifest.sig` so the manifest can embed `payload_digest` and be signed).
pub fn payload_digest(root: &Path) -> io::Result<String> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not a directory", root.display()),
        ));
    }
    let mut files = Vec::new();
    collect_payload_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut material = Vec::new();
    for (relative, path) in files {
        let bytes = fs::read(&path)?;
        let rel = relative.to_string_lossy().replace('\\', "/");
        material.extend_from_slice(rel.as_bytes());
        material.push(0);
        material.extend_from_slice(hex(&digest(&bytes)).as_bytes());
        material.push(b'\n');
    }
    Ok(format!("sha256:{}", hex(&digest(&material))))
}

fn collect_payload_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("refusing symlink in image: {}", path.display()),
            ));
        }
        if file_type.is_dir() {
            collect_payload_files(root, &path, out)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .map(|v| v.to_path_buf())
                .unwrap_or_else(|_| path.clone());
            if relative == Path::new(MANIFEST_FILENAME) || relative == Path::new(SIGNATURE_FILENAME)
            {
                continue;
            }
            out.push((relative, path));
        }
    }
    Ok(())
}

/// Verifies an image directory's `manifest.json`, `payload_digest`, and
/// Ed25519 signature against one or more trusted public keys.
#[derive(Clone, Debug)]
pub struct SignedBootChain {
    trusted_keys: Vec<PublicKey>,
}

impl SignedBootChain {
    pub fn new(trusted_keys: Vec<PublicKey>) -> Self {
        Self { trusted_keys }
    }

    pub fn from_key_file(path: &Path) -> Result<Self, BootError> {
        let text = fs::read_to_string(path).map_err(|e| {
            BootError::InvalidSignature(format!("could not read key {}: {e}", path.display()))
        })?;
        let key = PublicKey::parse(&text)
            .map_err(|e| BootError::InvalidSignature(format!("invalid public key: {e}")))?;
        Ok(Self::new(vec![key]))
    }

    /// Verify the manifest, payload digest, and Ed25519 signature of `root`.
    pub fn verify_image(&self, root: &Path) -> Result<ImageManifest, BootError> {
        if self.trusted_keys.is_empty() {
            return Err(BootError::InvalidSignature(
                "no trusted public keys configured".into(),
            ));
        }
        let manifest = ImageManifest::load(root)?;
        let actual_payload = payload_digest(root)?;
        if actual_payload != manifest.payload_digest {
            return Err(BootError::DigestMismatch {
                expected: manifest.payload_digest,
                actual: actual_payload,
            });
        }

        let signature = if let Some(sig_text) = &manifest.signature {
            Signature::parse(sig_text)
                .map_err(|e| BootError::InvalidSignature(format!("bad manifest signature: {e}")))?
        } else {
            let sig_path = root.join(SIGNATURE_FILENAME);
            let raw = fs::read(&sig_path).map_err(|_| {
                BootError::InvalidSignature(
                    "image manifest is unsigned and manifest.sig is missing".into(),
                )
            })?;
            if raw.len() == 64 {
                Signature::from_bytes(&raw).map_err(|e| {
                    BootError::InvalidSignature(format!("bad raw manifest.sig: {e}"))
                })?
            } else {
                let text = String::from_utf8(raw).map_err(|_| {
                    BootError::InvalidSignature(
                        "manifest.sig is neither 64-byte raw nor UTF-8".into(),
                    )
                })?;
                Signature::parse(&text)
                    .map_err(|e| BootError::InvalidSignature(format!("bad manifest.sig: {e}")))?
            }
        };

        let payload = manifest.signing_payload();
        let verified = self
            .trusted_keys
            .iter()
            .any(|key| key.verify(&payload, &signature));
        if !verified {
            return Err(BootError::InvalidSignature(format!(
                "Ed25519 signature verification failed for generation '{}'",
                manifest.label
            )));
        }

        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trips_and_payload_digest_ignores_manifest() {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-manifest-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("kernel"), b"kernel-bytes").unwrap();
        fs::write(dir.join("initrd"), b"initrd-bytes").unwrap();

        let before = payload_digest(&dir).unwrap();
        let manifest = ImageManifest {
            version: MANIFEST_VERSION,
            kind: ImageKind::Os,
            label: "0.1.0".into(),
            arch: "x86_64".into(),
            created_at: 1_700_000_000,
            git_commit: "abc1234".into(),
            kernel: "kernel".into(),
            initrd: Some("initrd".into()),
            rootfs: Some("rootfs.squashfs".into()),
            cmdline: "console=ttyS0 quiet".into(),
            payload_digest: before.clone(),
            key_id: Some("deadbeef".into()),
            signature: None,
        };
        fs::write(dir.join(MANIFEST_FILENAME), manifest.render()).unwrap();
        let after = payload_digest(&dir).unwrap();
        assert_eq!(before, after);

        let loaded = ImageManifest::load(&dir).unwrap();
        assert_eq!(loaded, manifest);

        let _ = fs::remove_dir_all(&dir);
    }
}
