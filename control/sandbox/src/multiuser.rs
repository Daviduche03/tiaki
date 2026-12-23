//! Multi-user OS boundaries: Linux UID/GID mapping and per-principal ledger isolation.
//!
//! Every Tiaki principal (`user:<id>`, `agent:<rt>:<ses>@user:<id>`,
//! `service:<id>`, `system`) resolves to a deterministic non-root UID/GID
//! boundary (reading `/etc/passwd` when the OS user exists, or mapping into
//! the isolated `20000..=59999` range) and a private `0700` ledger directory
//! under `$TIAKI_HOME/principals/<owner>/`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrincipalBoundary {
    pub principal: String,
    pub owner: String,
    pub uid: u32,
    pub gid: u32,
    pub home_dir: PathBuf,
    pub is_os_user: bool,
}

impl PrincipalBoundary {
    /// Resolve a Tiaki principal string into its Linux UID/GID and home boundary.
    pub fn resolve(principal: &str) -> Self {
        let owner = extract_owner(principal);

        if let Some((uid, gid, home)) = lookup_passwd(&owner) {
            return Self {
                principal: principal.to_string(),
                owner,
                uid,
                gid,
                home_dir: PathBuf::from(home),
                is_os_user: true,
            };
        }

        // Deterministic isolated non-root UID/GID in 20000..=59999.
        let id = deterministic_uid(&owner);
        let home_dir = if owner == "system" {
            PathBuf::from("/var/lib/tiaki/system")
        } else if let Some(svc) = owner.strip_prefix("service-") {
            PathBuf::from(format!("/var/lib/tiaki/services/{svc}"))
        } else {
            PathBuf::from(format!("/home/{owner}"))
        };

        Self {
            principal: principal.to_string(),
            owner,
            uid: id,
            gid: id,
            home_dir,
            is_os_user: false,
        }
    }

    /// Return the isolated per-principal ledger directory under `base_home`:
    /// `<base_home>/principals/<safe-owner>`.
    pub fn ledger_dir(&self, base_home: &Path) -> PathBuf {
        base_home
            .join("principals")
            .join(sanitize_owner(&self.owner))
    }

    /// Ensure the per-principal ledger directory exists with strict `0700`
    /// permissions on Unix so other local users cannot read or tamper with it.
    pub fn ensure_ledger_dir(&self, base_home: &Path) -> io::Result<PathBuf> {
        let dir = self.ledger_dir(base_home);
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }
}

fn extract_owner(principal: &str) -> String {
    if let Some(tail) = principal.rsplit("user:").next() {
        if principal.contains("user:") {
            let id = tail.split(['@', '/']).next().unwrap_or("local");
            if !id.is_empty() {
                return id.to_string();
            }
        }
    }
    if let Some(svc) = principal.strip_prefix("service:") {
        let id = svc.split(['@', '/']).next().unwrap_or("service");
        if !id.is_empty() {
            return format!("service-{id}");
        }
    }
    if principal == "system" {
        return "system".into();
    }
    sanitize_owner(principal)
}

fn sanitize_owner(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "local".into()
    } else {
        cleaned
    }
}

fn deterministic_uid(owner: &str) -> u32 {
    // FNV-1a 32-bit hash mapped into 20000..=59999 (never 0 / root).
    let mut hash: u32 = 0x811c_9dc5;
    for byte in owner.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    20_000 + (hash % 40_000)
}

fn lookup_passwd(username: &str) -> Option<(u32, u32, String)> {
    let text = fs::read_to_string("/etc/passwd").ok()?;
    for line in text.lines() {
        let mut parts = line.split(':');
        let name = parts.next()?;
        if name != username {
            continue;
        }
        let _pw = parts.next()?;
        let uid: u32 = parts.next()?.parse().ok()?;
        let gid: u32 = parts.next()?.parse().ok()?;
        let _gecos = parts.next()?;
        let home = parts.next()?.to_string();
        return Some((uid, gid, home));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_inherits_owning_user_boundary() {
        let user = PrincipalBoundary::resolve("user:ada");
        let agent = PrincipalBoundary::resolve("agent:opencode:ses_9@user:ada");
        assert_eq!(user.owner, "ada");
        assert_eq!(agent.owner, "ada");
        assert_eq!(user.uid, agent.uid);
        assert_eq!(user.gid, agent.gid);
        assert!(user.uid >= 1000 || user.is_os_user);
    }

    #[test]
    fn distinct_users_get_distinct_ledger_dirs() {
        let base = std::env::temp_dir().join(format!("tiaki-multiuser-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ada = PrincipalBoundary::resolve("user:ada");
        let bob = PrincipalBoundary::resolve("user:bob");
        let ada_dir = ada.ensure_ledger_dir(&base).unwrap();
        let bob_dir = bob.ensure_ledger_dir(&base).unwrap();
        assert_ne!(ada_dir, bob_dir);
        assert!(ada_dir.is_dir());
        assert!(bob_dir.is_dir());
        let _ = fs::remove_dir_all(&base);
    }
}
