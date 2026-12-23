//! Real filesystem CoW snapshots, SHA-256 directory diffs, and atomic rollback.
//!
//! Backs system mutations and sandboxed shell commands with directory-level
//! snapshots so any file creation, edit, or deletion can be inspected as a
//! concrete diff and rolled back cleanly on failure.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agentic_core_log::{digest, hex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotBackend {
    /// Btrfs Copy-on-Write subvolume snapshot.
    BtrfsCow,
    /// Filesystem reflink Copy-on-Write (`cp --reflink=auto` / `FICLONE`).
    ReflinkCow,
    /// Portable full directory copy (ext4 / tmpfs without reflink).
    DirectoryCopy,
}

impl SnapshotBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            SnapshotBackend::BtrfsCow => "btrfs-cow",
            SnapshotBackend::ReflinkCow => "reflink-cow",
            SnapshotBackend::DirectoryCopy => "directory-copy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsSnapshot {
    pub id: String,
    pub target: PathBuf,
    pub snapshot_dir: PathBuf,
    pub backend: SnapshotBackend,
    pub manifest: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl FsDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "no filesystem changes".into();
        }
        format!(
            "+{} added, ~{} modified, -{} deleted",
            self.added.len(),
            self.modified.len(),
            self.deleted.len()
        )
    }
}

/// Detect the best available snapshot backend for `target`.
pub fn detect_backend(target: &Path) -> SnapshotBackend {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = Command::new("stat")
            .args(["-f", "-c", "%T"])
            .arg(target)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            let fstype = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if fstype == "btrfs" && command_exists("btrfs") {
                return SnapshotBackend::BtrfsCow;
            }
            if matches!(fstype.as_str(), "btrfs" | "xfs" | "bcachefs") && command_exists("cp") {
                return SnapshotBackend::ReflinkCow;
            }
        }
    }
    let _ = target;
    SnapshotBackend::DirectoryCopy
}

/// Take a filesystem snapshot of `target` under `snapshot_root/<id>`.
pub fn create_snapshot(
    target: &Path,
    snapshot_root: &Path,
    id: impl Into<String>,
) -> io::Result<FsSnapshot> {
    if !target.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot target {} is not a directory", target.display()),
        ));
    }
    let id = id.into();
    fs::create_dir_all(snapshot_root)?;
    let snapshot_dir = snapshot_root.join(&id);
    if snapshot_dir.exists() {
        fs::remove_dir_all(&snapshot_dir)?;
    }

    let manifest = hash_tree(target)?;
    let mut backend = detect_backend(target);

    let cloned = match backend {
        SnapshotBackend::BtrfsCow => try_btrfs_snapshot(target, &snapshot_dir),
        SnapshotBackend::ReflinkCow => try_reflink_copy(target, &snapshot_dir),
        SnapshotBackend::DirectoryCopy => false,
    };

    if !cloned {
        backend = SnapshotBackend::DirectoryCopy;
        copy_tree(target, &snapshot_dir)?;
    }

    Ok(FsSnapshot {
        id,
        target: target.to_path_buf(),
        snapshot_dir,
        backend,
        manifest,
    })
}

/// Compute the exact file-level diff between `snapshot` and the current state
/// of `snapshot.target`.
pub fn diff_snapshot(snapshot: &FsSnapshot) -> io::Result<FsDiff> {
    let current = hash_tree(&snapshot.target)?;
    let mut diff = FsDiff::default();

    for (path, hash) in &current {
        match snapshot.manifest.get(path) {
            None => diff.added.push(path.clone()),
            Some(old_hash) if old_hash != hash => diff.modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in snapshot.manifest.keys() {
        if !current.contains_key(path) {
            diff.deleted.push(path.clone());
        }
    }

    Ok(diff)
}

/// Restore `snapshot.target` back to the exact state captured in `snapshot`.
/// Removes any files/directories added after the snapshot and restores all
/// modified or deleted files.
pub fn rollback_snapshot(snapshot: &FsSnapshot) -> io::Result<()> {
    if !snapshot.snapshot_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot {} is missing", snapshot.snapshot_dir.display()),
        ));
    }

    // Remove everything currently inside target (keeping the target dir itself).
    if snapshot.target.is_dir() {
        for entry in fs::read_dir(&snapshot.target)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    } else {
        fs::create_dir_all(&snapshot.target)?;
    }

    // Restore from snapshot (preferring reflink when available).
    if !try_reflink_contents(&snapshot.snapshot_dir, &snapshot.target) {
        copy_tree(&snapshot.snapshot_dir, &snapshot.target)?;
    }
    Ok(())
}

/// Hash every regular file under `root` into a sorted `relative_path -> sha256` map.
pub fn hash_tree(root: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    collect_hashes(root, root, &mut out)?;
    Ok(out)
}

fn collect_hashes(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_hashes(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&path)?;
            out.insert(rel, format!("sha256:{}", hex(&digest(&bytes))));
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn try_btrfs_snapshot(target: &Path, snapshot_dir: &Path) -> bool {
    Command::new("btrfs")
        .args(["subvolume", "snapshot", "-r"])
        .arg(target)
        .arg(snapshot_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn try_reflink_copy(target: &Path, snapshot_dir: &Path) -> bool {
    Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(target)
        .arg(snapshot_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn try_reflink_contents(src: &Path, dst: &Path) -> bool {
    let Ok(entries) = fs::read_dir(src) else {
        return false;
    };
    for entry in entries.flatten() {
        let ok = Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .arg(entry.path())
            .arg(dst.join(entry.file_name()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tiaki-fs-snap-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn snapshots_diffs_and_rolls_back_real_directory() {
        let root = temp_dir("rollback");
        let work = root.join("work");
        let snaps = root.join("snaps");
        fs::create_dir_all(work.join("etc")).unwrap();
        fs::write(work.join("etc/config.toml"), "mode = \"safe\"\n").unwrap();
        fs::write(work.join("keep.txt"), "original\n").unwrap();

        let snap = create_snapshot(&work, &snaps, "txn_1").expect("snapshot");
        assert!(diff_snapshot(&snap).unwrap().is_empty());

        // Simulate a bad mutation: modify one file, delete one file, add one file.
        fs::write(work.join("etc/config.toml"), "mode = \"broken\"\n").unwrap();
        fs::remove_file(work.join("keep.txt")).unwrap();
        fs::write(work.join("rogue.txt"), "unwanted\n").unwrap();

        let diff = diff_snapshot(&snap).unwrap();
        assert_eq!(diff.added, vec!["rogue.txt"]);
        assert_eq!(diff.modified, vec!["etc/config.toml"]);
        assert_eq!(diff.deleted, vec!["keep.txt"]);

        // Roll back the entire directory to pre-transaction state.
        rollback_snapshot(&snap).expect("rollback");
        assert!(diff_snapshot(&snap).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(work.join("etc/config.toml")).unwrap(),
            "mode = \"safe\"\n"
        );
        assert_eq!(
            fs::read_to_string(work.join("keep.txt")).unwrap(),
            "original\n"
        );
        assert!(!work.join("rogue.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
