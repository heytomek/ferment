//! Homebrew 7's tap trust: formulae, casks and commands of third-party taps
//! load only when the tap or the item is in the trust store, unless
//! `HOMEBREW_NO_REQUIRE_TAP_TRUST` is set. The store is brew's own
//! `trust.json` (`$HOMEBREW_USER_CONFIG_HOME/trust.json`, normally
//! `~/.homebrew/trust.json`), so brew and fm share every decision.
//!
//! A tap on its default GitHub remote is referenced as `user/repo`; a tap
//! with another remote is referenced by its normalised remote URL, and its
//! items as `<url>/<name>` (brew's `Tap#reference`).

use crate::config::Paths;
use crate::tap::TapName;
use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};
use std::path::PathBuf;

/// What a trust entry names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tap,
    Formula,
    Cask,
    Command,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Tap, Kind::Formula, Kind::Cask, Kind::Command];

    /// The key in `trust.json`.
    fn key(self) -> &'static str {
        match self {
            Kind::Tap => "trustedtaps",
            Kind::Formula => "trustedformulae",
            Kind::Cask => "trustedcasks",
            Kind::Command => "trustedcommands",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Tap => "tap",
            Kind::Formula => "formula",
            Kind::Cask => "cask",
            Kind::Command => "command",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Kind::Tap => "taps",
            Kind::Formula => "formulae",
            Kind::Cask => "casks",
            Kind::Command => "commands",
        }
    }
}

/// brew's `trust.json`: `$HOMEBREW_USER_CONFIG_HOME/trust.json`, where that
/// directory defaults to `$XDG_CONFIG_HOME/homebrew` when it exists, else
/// `~/.homebrew`.
pub fn trust_file() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let config_home = std::env::var("HOMEBREW_USER_CONFIG_HOME")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| {
            std::env::var("XDG_CONFIG_HOME")
                .ok()
                .filter(|dir| !dir.is_empty())
                .map(|dir| format!("{dir}/homebrew"))
                .filter(|dir| std::path::Path::new(dir).is_dir())
                .unwrap_or_else(|| format!("{home}/.homebrew"))
        });
    PathBuf::from(config_home).join("trust.json")
}

fn read_store() -> Map<String, Value> {
    read_store_strict(&trust_file()).unwrap_or_default()
}

/// The store for a change: a missing file is empty, but an unreadable or
/// malformed one is an error, so that a change never drops the other
/// decisions (the file is shared with brew).
fn read_store_strict(file: &std::path::Path) -> anyhow::Result<Map<String, Value>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => anyhow::bail!("read {}: {error}", file.display()),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => anyhow::bail!(
            "{} is not a JSON object. Fix or delete it, then run the command again",
            file.display()
        ),
        Err(error) => anyhow::bail!(
            "{} is not valid JSON ({error}). Fix or delete it, then run the command again",
            file.display()
        ),
    }
}

/// The entries of one kind, lowercased like brew's.
pub fn entries(kind: Kind) -> Vec<String> {
    read_store()
        .get(kind.key())
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_lowercase)
        .collect()
}

/// Whether loading third-party tap items needs trust.
pub fn required() -> bool {
    std::env::var_os("HOMEBREW_NO_REQUIRE_TAP_TRUST").is_none()
}

/// brew's `Tap.normalize_remote`: lowercase; every GitHub form becomes
/// `https://github.com/<owner>/<repo>`; for GitHub, GitLab and Codeberg a
/// `.git` suffix and trailing slashes are dropped.
pub fn normalize_remote(remote: &str) -> String {
    use std::sync::LazyLock;
    static GITHUB: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^(?:[a-z][a-z0-9+.-]*://(?:[^@/]+@)?github\.com/|(?:[^@/]+@)?github\.com:)",
        )
        .expect("valid regex")
    });
    static HOST: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:[a-z][a-z0-9+.-]*://)?(?:[^@/]+@)?([^/:]+)").expect("valid regex")
    });
    let remote = remote.trim().to_lowercase();
    let remote = GITHUB.replace(&remote, "https://github.com/").into_owned();
    let host = HOST
        .captures(&remote)
        .and_then(|c| c.get(1))
        .map_or("", |m| m.as_str());
    if !matches!(host, "github.com" | "gitlab.com" | "codeberg.org") {
        return remote;
    }
    let trimmed = remote.trim_end_matches('/');
    trimmed.strip_suffix(".git").unwrap_or(trimmed).to_owned()
}

/// The `origin` URL in the tap's `.git/config`.
fn tap_remote(paths: &Paths, tap: &TapName) -> Option<String> {
    let config = std::fs::read_to_string(tap.path(paths).join(".git/config")).ok()?;
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_origin = line == "[remote \"origin\"]";
        } else if in_origin
            && let Some(url) = line.strip_prefix("url").map(str::trim_start)
            && let Some(url) = url.strip_prefix('=')
        {
            return Some(url.trim().to_owned());
        }
    }
    None
}

/// brew's `Tap#reference`: `user/repo` on the default remote, else the
/// normalised remote URL.
pub fn tap_reference(paths: &Paths, tap: &TapName) -> String {
    match tap_remote(paths, tap) {
        Some(remote) if normalize_remote(&remote) != normalize_remote(&tap.remote()) => {
            normalize_remote(&remote)
        }
        _ => tap.full(),
    }
}

/// Official taps always; others when the trust store lists them.
pub fn tap_trusted(paths: &Paths, tap: &TapName) -> bool {
    if tap.is_official() {
        return true;
    }
    let reference = tap_reference(paths, tap);
    entries(Kind::Tap)
        .iter()
        .any(|entry| *entry == reference || normalize_remote(entry) == reference)
}

/// Whether `name` of `tap` may load: its tap is trusted, or the item is.
pub fn item_trusted(paths: &Paths, kind: Kind, tap: &TapName, name: &str) -> bool {
    if tap_trusted(paths, tap) {
        return true;
    }
    let name = name.to_lowercase();
    let items = entries(kind);
    items.contains(&format!("{}/{name}", tap.full()))
        || items.contains(&format!("{}/{name}", tap_reference(paths, tap)))
}

/// Fail like brew when an untrusted tap item would load.
pub fn require(paths: &Paths, kind: Kind, tap: &TapName, name: &str) -> Result<()> {
    if !required() || item_trusted(paths, kind, tap, name) {
        return Ok(());
    }
    let full = format!("{}/{name}", tap.full());
    bail!(
        "Refusing to load {kind} {full} from untrusted tap {tap}.\nRun `fm trust --{kind} {full}` or `fm trust {tap}` to trust it",
        kind = kind.name(),
        tap = tap.full()
    )
}

/// The trust store entry for an item: `user/repo/name`, or
/// `<remote url>/name` for a tap with a custom remote.
pub fn item_entry(paths: &Paths, tap: &TapName, name: &str) -> String {
    format!("{}/{}", tap_reference(paths, tap), name.to_lowercase())
}

/// Add (`add`) or remove an entry. Returns whether the store changed.
/// Writes like brew: sorted entries, pretty JSON, mode 0600, the file
/// removed when empty, under an exclusive lock on `trust.json.lock`.
pub fn update(kind: Kind, entry: &str, add: bool) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    let file = trust_file();
    let dir = file
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    if !dir.exists() {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mode = std::fs::metadata(&dir)?.permissions().mode();
    if mode & 0o022 != 0 {
        bail!(
            "Refusing to write insecure trust store: trust store directory {} is group or world writable. Run `chmod go-w {}`",
            dir.display(),
            dir.display()
        );
    }
    let lock = std::fs::File::create(dir.join("trust.json.lock"))?;
    lock.lock()?;
    let mut store = read_store_strict(&file)?;
    let entry = entry.to_lowercase();
    let mut list: Vec<String> = store
        .get(kind.key())
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_lowercase)
        .collect();
    let changed = if add {
        !list.contains(&entry) && {
            list.push(entry);
            true
        }
    } else {
        let before = list.len();
        list.retain(|item| *item != entry);
        list.len() != before
    };
    if !changed {
        return Ok(false);
    }
    list.sort();
    if list.is_empty() {
        store.remove(kind.key());
    } else {
        store.insert(kind.key().to_owned(), list.into());
    }
    if store.is_empty() {
        let _ = std::fs::remove_file(&file);
        return Ok(true);
    }
    let text = serde_json::to_string_pretty(&Value::Object(store))? + "\n";
    crate::store::write_atomic(&file, text.as_bytes())?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_normalise_like_brew() {
        for (remote, want) in [
            (
                "git@github.com:User/homebrew-Tap.git",
                "https://github.com/user/homebrew-tap",
            ),
            (
                "https://github.com/user/homebrew-tap/",
                "https://github.com/user/homebrew-tap",
            ),
            (
                "ssh://git@github.com/user/homebrew-tap.git",
                "https://github.com/user/homebrew-tap",
            ),
            ("https://gitlab.com/a/b.git", "https://gitlab.com/a/b"),
            ("https://example.com/a/b.git", "https://example.com/a/b.git"),
        ] {
            assert_eq!(normalize_remote(remote), want, "{remote}");
        }
    }

    /// A change reads the shared store strictly, so a malformed file stops
    /// the change instead of being replaced by one entry.
    #[test]
    fn changes_refuse_a_malformed_store() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("trust.json");
        assert!(read_store_strict(&file).unwrap().is_empty());
        std::fs::write(&file, "{\"taps\": [\"a/b\"],}").unwrap();
        assert!(read_store_strict(&file).is_err());
        std::fs::write(&file, "[]").unwrap();
        assert!(read_store_strict(&file).is_err());
    }
}
