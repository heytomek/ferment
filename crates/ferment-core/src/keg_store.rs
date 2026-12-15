//! Kegs that were already unpacked and relocated, kept so a later install of
//! the same bottle (after `fm uninstall`, or by `fm reinstall`) clones the
//! finished tree instead of inflating and relocating it again.
//!
//! Layout: `<prefix>/var/ferment/kegs/<key>/` is the keg tree as it was right
//! after relocation (before the receipt, post-install steps and linking) and
//! `<key>.changed` is a `Sidecar`: the relocated files for the receipt and
//! the hard links inside the keg (APFS clones do not keep hard links). An entry is
//! valid when both exist. There is no database: any entry may be deleted at
//! any time, and the next install then unpacks the bottle as usual.
//!
//! Entries are copy-on-write clones (APFS `clonefile` on macOS, `FICLONE` on
//! Linux file systems that support it), so a store entry and the installed
//! keg share their data blocks until one of them changes. Kegs are never
//! hard-linked to the store: brew and post-install steps write into kegs in
//! place, which would silently change the stored copy.

use anyhow::{Context as _, Result};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::config::Config;

/// Bump when relocation output changes, so old entries are not reused.
/// 3: Linux relocates `:any_skip_relocation` bottles built before Homebrew 5.1.15.
const FORMAT: u32 = 3;

pub fn dir(config: &Config) -> PathBuf {
    config.paths.prefix.join("var/ferment/kegs")
}

/// The entry name for a bottle relocated with `pairs` (and, for bottles
/// built for another prefix, `build_prefix`). The bottle sha256 comes first
/// so entries are easy to match to cached bottles.
pub fn key(
    bottle_sha256: &str,
    pairs: &[(String, String)],
    build_prefix: Option<&(String, String)>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("ferment keg store {FORMAT}\n{bottle_sha256}\n"));
    for (from, to) in pairs {
        hasher.update(format!("{from}\0{to}\n"));
    }
    if let Some((from, to)) = build_prefix {
        hasher.update(format!("build {from}\0{to}\n"));
    }
    let digest = hasher.finalize();
    let suffix = crate::hex(&digest[..8]);
    format!("{bottle_sha256}-{suffix}")
}

/// `FERMENT_KEG_STORE`: `0` turns the store off, `1` keeps entries even where
/// they must be full copies, anything else (the default) keeps them only
/// where cloning is copy-on-write.
fn mode() -> Option<bool> {
    match std::env::var("FERMENT_KEG_STORE").as_deref() {
        Ok("0") => None,
        Ok("1") => Some(true),
        _ => Some(false),
    }
}

/// What an entry needs besides its tree. Paths are keg-relative.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Sidecar {
    /// Files relocation changed, for the receipt's `changed_files`.
    pub changed: Vec<String>,
    /// `(existing file, other name)` pairs that share one inode in the keg.
    pub hard_links: Vec<(String, String)>,
}

/// The entry for `key` and its sidecar, when a complete entry exists.
pub fn lookup(config: &Config, key: &str) -> Option<(PathBuf, Sidecar)> {
    mode()?;
    let store = dir(config);
    let entry = store.join(key);
    let sidecar = store.join(format!("{key}.changed"));
    let recorded: Sidecar = serde_json::from_slice(&fs::read(&sidecar).ok()?).ok()?;
    if !entry.is_dir() {
        return None;
    }
    // The sidecar's mtime is the entry's last use, for `fm cleanup`.
    if let Ok(file) = fs::File::options().append(true).open(&sidecar) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some((entry, recorded))
}

/// Whether files in `dir` can be cloned copy-on-write (always on macOS
/// APFS; on Linux only on file systems with `FICLONE`, such as btrfs and
/// XFS). Probed once per process with two scratch files.
fn copy_on_write(dir: &Path) -> bool {
    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| {
        let source = dir.join(format!(".probe-{}", std::process::id()));
        let target = dir.join(format!(".probe-{}-clone", std::process::id()));
        let cloned =
            fs::write(&source, b"probe").is_ok() && reflink_copy::reflink(&source, &target).is_ok();
        let _ = fs::remove_file(&source);
        let _ = fs::remove_file(&target);
        cloned
    })
}

/// Clone the tree at `from` to the new path `to` (which must not exist):
/// one `clonefile` call on macOS, otherwise per file with `FICLONE` or a
/// copy, preserving modes, mtimes, symlinks and hard links inside the tree.
pub fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    if cfg!(target_os = "macos") && reflink_copy::reflink(from, to).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_dir_all(to);
    // Walk once: directories in order, then files (cloned in parallel),
    // then symlinks and in-tree hard links.
    let mut dirs = vec![PathBuf::new()];
    let mut files: Vec<(PathBuf, fs::Metadata)> = Vec::new();
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut hard_links: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut inodes: std::collections::HashMap<(u64, u64), PathBuf> =
        std::collections::HashMap::new();
    let mut index = 0;
    while index < dirs.len() {
        let relative = dirs[index].clone();
        index += 1;
        for item in fs::read_dir(from.join(&relative))
            .with_context(|| format!("read {}", from.join(&relative).display()))?
        {
            let item = item?;
            let path = relative.join(item.file_name());
            let meta = item.metadata()?;
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.file_type().is_symlink() {
                links.push((fs::read_link(item.path())?, path));
            } else if meta.nlink() > 1 {
                match inodes.entry((meta.dev(), meta.ino())) {
                    std::collections::hash_map::Entry::Occupied(first) => {
                        hard_links.push((first.get().clone(), path));
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(path.clone());
                        files.push((path, meta));
                    }
                }
            } else {
                files.push((path, meta));
            }
        }
    }
    for relative in &dirs {
        let target = to.join(relative);
        fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;
    }
    {
        use rayon::prelude::*;
        files
            .par_iter()
            .try_for_each(|(relative, meta)| -> Result<()> {
                let (source, target) = (from.join(relative), to.join(relative));
                reflink_copy::reflink_or_copy(&source, &target).with_context(|| {
                    format!("copy {} to {}", source.display(), target.display())
                })?;
                if let Ok(modified) = meta.modified() {
                    let _ = fs::File::open(&target).and_then(|file| file.set_modified(modified));
                }
                Ok(())
            })?;
    }
    for (link, relative) in links {
        std::os::unix::fs::symlink(&link, to.join(&relative))
            .with_context(|| format!("create the symlink {}", to.join(&relative).display()))?;
    }
    for (first, relative) in hard_links {
        fs::hard_link(to.join(&first), to.join(&relative))
            .with_context(|| format!("create the hard link {}", to.join(&relative).display()))?;
    }
    for relative in dirs.iter().rev() {
        if let Ok(meta) = fs::metadata(from.join(relative)) {
            let _ = fs::set_permissions(to.join(relative), meta.permissions());
        }
    }
    Ok(())
}

/// Clone the entry at `entry` to `dest` and restore the keg's hard links.
pub fn materialize(entry: &Path, dest: &Path, hard_links: &[(String, String)]) -> Result<()> {
    clone_tree(entry, dest)?;
    for (first, other) in hard_links {
        let target = dest.join(other);
        let _ = fs::remove_file(&target);
        fs::hard_link(dest.join(first), &target)
            .with_context(|| format!("create the hard link {}", target.display()))?;
    }
    Ok(())
}

/// Keep a clone of the relocated keg at `keg` under `key`. Does nothing when
/// the store is off, the entry exists, or (by default) clones would be full
/// copies. The entry appears atomically: a crash leaves only a `.tmp-*`
/// directory, which `prune` removes.
pub fn publish(config: &Config, key: &str, keg: &Path, sidecar: &Sidecar) -> Result<()> {
    let Some(force) = mode() else { return Ok(()) };
    let store = dir(config);
    let entry = store.join(key);
    if entry.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(&store).with_context(|| format!("create {}", store.display()))?;
    if !force && !copy_on_write(&store) {
        return Ok(());
    }
    let staging = store.join(format!("{key}.tmp-{}", std::process::id()));
    let staged = clone_tree(keg, &staging).and_then(|()| {
        crate::store::write_atomic(
            &store.join(format!("{key}.changed")),
            &serde_json::to_vec(sidecar)?,
        )
    });
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    match fs::rename(&staging, &entry) {
        Ok(()) => Ok(()),
        // Another install published the same entry first.
        Err(_) if entry.is_dir() => {
            let _ = fs::remove_dir_all(&staging);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error).with_context(|| format!("publish {}", entry.display()))
        }
    }
}

/// Unfinished entries, and entries (with their `.changed` files) unused for
/// longer than `max_age`, for `fm cleanup` to remove. `Duration::ZERO`
/// selects every entry.
pub fn stale(config: &Config, max_age: Duration) -> Vec<PathBuf> {
    let store = dir(config);
    let Ok(items) = fs::read_dir(&store) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut stale = Vec::new();
    for item in items.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().into_owned();
        // `<key>.tmp-<pid>` and `.probe-<pid>...`, unless that process runs.
        let writer = name
            .split_once(".tmp-")
            .map(|(_, pid)| pid)
            .or_else(|| name.strip_prefix(".probe-"));
        if let Some(pid) = writer {
            if !crate::install::process_alive(pid) {
                stale.push(path);
            }
        } else if let Some(key) = name.strip_suffix(".changed") {
            // The sidecar's mtime is the entry's last use.
            let unused = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .map_or(true, |used| {
                    now.duration_since(used).unwrap_or_default() >= max_age
                });
            if unused {
                stale.push(store.join(key));
                stale.push(path);
            }
        } else if !store.join(format!("{name}.changed")).exists() {
            // An entry without its sidecar is incomplete.
            stale.push(path);
        }
    }
    stale.sort();
    stale.dedup();
    stale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_tree_keeps_modes_mtimes_symlinks_and_hard_links() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        fs::create_dir_all(from.join("bin")).unwrap();
        fs::write(from.join("bin/tool"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(from.join("bin/tool"), fs::Permissions::from_mode(0o555)).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::open(from.join("bin/tool"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::hard_link(from.join("bin/tool"), from.join("bin/tool-again")).unwrap();
        std::os::unix::fs::symlink("tool", from.join("bin/alias")).unwrap();
        let to = root.path().join("to");
        clone_tree(&from, &to).unwrap();
        let meta = fs::metadata(to.join("bin/tool")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o555);
        assert_eq!(meta.modified().unwrap(), old);
        assert_eq!(
            fs::read_link(to.join("bin/alias")).unwrap(),
            Path::new("tool")
        );
        assert_eq!(fs::read(to.join("bin/tool-again")).unwrap(), b"#!/bin/sh\n");
        // A change to the clone never reaches the source.
        fs::set_permissions(to.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(to.join("bin/tool"), b"changed").unwrap();
        assert_eq!(fs::read(from.join("bin/tool")).unwrap(), b"#!/bin/sh\n");
    }

    #[test]
    fn stale_selects_unfinished_and_unused_entries() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().to_path_buf();
        let platform = crate::config::Platform::detect();
        let paths = crate::config::Paths::resolve(&platform, |name| {
            (name == "FERMENT_PREFIX").then(|| prefix.clone())
        });
        let config = Config { platform, paths };
        let store = dir(&config);
        for name in ["fresh", "old", "orphan", "half.tmp-12"] {
            fs::create_dir_all(store.join(name)).unwrap();
        }
        fs::write(
            store.join("fresh.changed"),
            br#"{"changed":[],"hard_links":[]}"#,
        )
        .unwrap();
        fs::write(
            store.join("old.changed"),
            br#"{"changed":[],"hard_links":[]}"#,
        )
        .unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(200 * 86_400);
        fs::File::options()
            .append(true)
            .open(store.join("old.changed"))
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let names = |paths: Vec<PathBuf>| -> Vec<String> {
            paths
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(stale(&config, Duration::from_secs(120 * 86_400))),
            ["half.tmp-12", "old", "old.changed", "orphan"]
        );
        assert_eq!(names(stale(&config, Duration::ZERO)).len(), 6);
        assert!(lookup(&config, "fresh").is_some());
        assert!(lookup(&config, "orphan").is_none());
    }

    #[test]
    fn keys_change_with_the_relocation_inputs() {
        let pairs = vec![("@@HOMEBREW_PREFIX@@".to_owned(), "/opt/homebrew".to_owned())];
        let one = key("abc", &pairs, None);
        assert!(one.starts_with("abc-"));
        assert_ne!(one, key("abd", &pairs, None));
        assert_ne!(one, key("abc", &[], None));
        let build = ("/usr/local".to_owned(), "/opt/homebrew".to_owned());
        assert_ne!(one, key("abc", &pairs, Some(&build)));
    }
}
