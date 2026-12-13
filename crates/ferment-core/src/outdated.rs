//! Outdated formulae and casks, with brew's rules (`Formula#outdated_kegs`,
//! `Cask#outdated_version`).
//!
//! A formula is outdated when none of its installed kegs is current. A keg
//! is current when its version scheme and package version are not behind
//! the index's and it is opt-linked, linked, or the formula is pinned. A
//! HEAD keg keeps the formula current (checking HEAD needs a fetch). A
//! disabled formula is never outdated. A cask is outdated when its
//! installed version differs from the index's, except for `version :latest`
//! casks (only with `--greedy`, and ferment cannot compare download
//! checksums offline, so they are never reported) and `auto_updates` casks
//! (only with `--greedy`/`--greedy-auto-updates`, or when the single app's
//! bundle version is older than the index's version).

use crate::index::{CaskId, FormulaId, Index, cask_flags, formula_flags};
use crate::query::installed::{InstalledCask, Rack};
use crate::version::{PkgVersion, Version};
use std::cmp::Ordering;

/// One outdated formula or cask, as `outdated --json=v2` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outdated {
    pub name: String,
    pub installed_versions: Vec<String>,
    pub current_version: String,
    pub pinned: bool,
    pub pinned_version: Option<String>,
}

/// The receipt's `source.versions.version_scheme` of a keg.
fn keg_scheme(keg: &crate::cellar::Keg) -> u32 {
    keg.receipt().map_or(0, |receipt| receipt.version_scheme())
}

/// The outdated kegs of an installed formula, oldest first; empty when the
/// formula is current (brew's `outdated_kegs`).
pub fn outdated_kegs(index: &Index, rack: &Rack, id: FormulaId) -> Vec<String> {
    if index.formula_flags(id) & formula_flags::DISABLED != 0 {
        return Vec::new();
    }
    let latest_scheme = index.formula_version_scheme(id);
    let latest = PkgVersion::parse(&index.formula_pkg_version(id));
    let latest_text = index.formula_pkg_version(id);
    let mut kegs: Vec<(u32, &crate::cellar::Keg)> =
        rack.kegs.iter().map(|keg| (keg_scheme(keg), keg)).collect();
    for (scheme, keg) in &kegs {
        if Version::new(&keg.version).is_head() {
            return Vec::new();
        }
        let version = PkgVersion::parse(&keg.version);
        if latest_scheme > *scheme && latest_text != keg.version {
            continue;
        }
        if latest_scheme == *scheme && latest.compare(&version) == Ordering::Greater {
            continue;
        }
        let linked = rack.opt.as_deref() == Some(keg.version.as_str())
            || rack.linked.as_deref() == Some(keg.version.as_str());
        if !linked && rack.pinned.is_none() {
            continue;
        }
        return Vec::new();
    }
    kegs.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| PkgVersion::parse(&a.1.version).compare(&PkgVersion::parse(&b.1.version)))
    });
    kegs.into_iter()
        .map(|(_, keg)| keg.version.clone())
        .collect()
}

/// The outdated entry of an installed core formula, or `None` when current.
pub fn formula(index: &Index, rack: &Rack, id: FormulaId) -> Option<Outdated> {
    let kegs = outdated_kegs(index, rack, id);
    if kegs.is_empty() {
        return None;
    }
    Some(Outdated {
        name: rack.full_name(),
        installed_versions: kegs,
        current_version: index.formula_pkg_version(id),
        pinned: rack.pinned.is_some(),
        pinned_version: rack.pinned.clone(),
    })
}

/// Greedy options of `outdated`/`upgrade` for casks.
#[derive(Debug, Clone, Copy, Default)]
pub struct Greedy {
    pub all: bool,
    pub latest: bool,
    pub auto_updates: bool,
}

/// `CFBundleShortVersionString` and `CFBundleVersion` of an app bundle whose
/// `Info.plist` is XML. Binary property lists give `None`.
fn bundle_versions(app: &std::path::Path) -> Option<(Option<String>, Option<String>)> {
    let text = std::fs::read_to_string(app.join("Contents/Info.plist")).ok()?;
    let value = |key: &str| {
        let at = text.find(&format!("<key>{key}</key>"))?;
        let rest = &text[at..];
        let start = rest.find("<string>")? + "<string>".len();
        let end = rest[start..].find("</string>")? + start;
        Some(rest[start..end].trim().to_owned())
    };
    Some((
        value("CFBundleShortVersionString"),
        value("CFBundleVersion"),
    ))
}

/// Whether a single-app `auto_updates` cask's app is older than the index's
/// version (a simplified `auto_updates_bundle_outdated?`).
fn app_behind(index: &Index, id: CaskId, current: &str) -> bool {
    let Ok(record) = index.cask_record(id) else {
        return false;
    };
    let apps: Vec<&str> = record
        .raw_artifacts
        .iter()
        .filter(|artifact| artifact.get(0).and_then(|key| key.as_str()) == Some(":app"))
        .filter_map(|artifact| {
            artifact
                .get(1)
                .and_then(|args| args.get(0))
                .and_then(|name| name.as_str())
        })
        .collect();
    let [app] = apps.as_slice() else { return false };
    let app_name = app.rsplit('/').next().unwrap_or(app);
    let appdir = std::env::var("HOMEBREW_CASK_OPTS")
        .ok()
        .and_then(|opts| {
            opts.split_whitespace()
                .find_map(|opt| opt.strip_prefix("--appdir=").map(str::to_owned))
        })
        .unwrap_or_else(|| "/Applications".to_owned());
    let Some((short, long)) = bundle_versions(&std::path::Path::new(&appdir).join(app_name)) else {
        return false;
    };
    let versions: Vec<String> = [short.clone(), long.clone()]
        .into_iter()
        .flatten()
        .collect();
    if versions.is_empty() {
        return false;
    }
    let exact = [
        versions.clone(),
        vec![versions.join(","), versions.join("-")],
    ]
    .concat();
    if exact.iter().any(|candidate| candidate == current) {
        return false;
    }
    let tap_short = current.split(',').next().unwrap_or(current);
    match short {
        Some(short) => Version::new(&short).compare(&Version::new(tap_short)) == Ordering::Less,
        None => false,
    }
}

/// The outdated entry of an installed cask, or `None` when current.
pub fn cask(
    index: &Index,
    installed: &InstalledCask,
    id: CaskId,
    greedy: Greedy,
) -> Option<Outdated> {
    let flags = index.cask_flags(id);
    if flags & cask_flags::DISABLED != 0 || flags & cask_flags::VERSION_LATEST != 0 {
        return None;
    }
    let current = index.cask_version(id);
    if installed.version == current {
        return None;
    }
    let auto_updates = flags & cask_flags::AUTO_UPDATES != 0;
    let outdated = if !auto_updates || greedy.all || greedy.auto_updates {
        true
    } else {
        std::env::var_os("HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS").is_none()
            && app_behind(index, id, current)
    };
    outdated.then(|| Outdated {
        name: installed.token.clone(),
        installed_versions: vec![installed.version.clone()],
        current_version: current.to_owned(),
        pinned: installed.pinned.is_some(),
        pinned_version: installed.pinned.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Arch, Os, Paths, Platform};

    const PAYLOAD: &str = r#"{"metadata":{"homebrew_version":"7.0.0","bottle_tag":"arm64_sequoia","generated_at":1},
"formulae":{"foo":{"desc":"Foo","stable_version":"1.2","revision":1},
"gone":{"desc":"Gone","stable_version":"2.0","disable_args":{":date":"2000-01-01",":because":":unmaintained"}}},
"casks":{"app":{"names":["App"],"desc":"An app","version":"2.0"},
"selfupdating":{"names":["Self"],"version":"3.0","auto_updates":true}},
"formula_aliases":{},"formula_renames":{},"cask_renames":{},"formula_tap_migrations":{},"cask_tap_migrations":{}}"#;

    fn setup() -> (tempfile::TempDir, Paths, Index) {
        let dir = tempfile::tempdir().unwrap();
        let platform = Platform {
            os: Os::Macos,
            arch: Arch::Arm64,
            macos_version: Some((15, 0)),
        };
        let bytes = crate::index::build(PAYLOAD, &platform, (1, 2)).unwrap();
        let index_path = dir.path().join("index");
        std::fs::write(&index_path, bytes).unwrap();
        let mut paths = Paths::from_env(&platform);
        paths.prefix = dir.path().join("prefix");
        paths.cellar = paths.prefix.join("Cellar");
        paths.caskroom = paths.prefix.join("Caskroom");
        (dir, paths, Index::open(&index_path).unwrap())
    }

    fn keg(paths: &Paths, name: &str, version: &str, link: bool) {
        std::fs::create_dir_all(paths.cellar.join(name).join(version)).unwrap();
        if link {
            std::fs::create_dir_all(paths.opt()).unwrap();
            let _ = std::fs::remove_file(paths.opt().join(name));
            std::os::unix::fs::symlink(
                format!("../Cellar/{name}/{version}"),
                paths.opt().join(name),
            )
            .unwrap();
        }
    }

    #[test]
    fn older_linked_keg_is_outdated_and_current_one_is_not() {
        let (_dir, paths, index) = setup();
        let foo = index.formula_id("foo").unwrap();
        keg(&paths, "foo", "1.1", true);
        let rack = Rack::read(&paths, "foo").unwrap();
        let entry = formula(&index, &rack, foo).unwrap();
        assert_eq!(entry.installed_versions, ["1.1"]);
        assert_eq!(entry.current_version, "1.2_1");
        keg(&paths, "foo", "1.2_1", true);
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_none());
    }

    #[test]
    fn unlinked_current_keg_is_outdated_unless_pinned() {
        let (_dir, paths, index) = setup();
        let foo = index.formula_id("foo").unwrap();
        keg(&paths, "foo", "1.2_1", false);
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_some());
        std::fs::create_dir_all(paths.pinned()).unwrap();
        std::os::unix::fs::symlink("../../../Cellar/foo/1.2_1", paths.pinned().join("foo"))
            .unwrap();
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_none());
    }

    #[test]
    fn disabled_formulae_are_never_outdated() {
        let (_dir, paths, index) = setup();
        let gone = index.formula_id("gone").unwrap();
        keg(&paths, "gone", "1.0", true);
        let rack = Rack::read(&paths, "gone").unwrap();
        assert!(formula(&index, &rack, gone).is_none());
    }

    fn install_cask(paths: &Paths, token: &str, version: &str) -> InstalledCask {
        let casks = paths
            .caskroom
            .join(token)
            .join(".metadata")
            .join(version)
            .join("20260101000000.000")
            .join("Casks");
        std::fs::create_dir_all(&casks).unwrap();
        std::fs::write(casks.join(format!("{token}.json")), "{}").unwrap();
        std::fs::create_dir_all(paths.caskroom.join(token).join(version)).unwrap();
        InstalledCask::read(paths, token).unwrap()
    }

    #[test]
    fn casks_compare_version_strings_and_skip_auto_updates() {
        let (_dir, paths, index) = setup();
        let app = install_cask(&paths, "app", "1.0");
        let entry = cask(
            &index,
            &app,
            index.cask_id("app").unwrap(),
            Greedy::default(),
        )
        .unwrap();
        assert_eq!(entry.installed_versions, ["1.0"]);
        assert_eq!(entry.current_version, "2.0");
        let selfupdating = install_cask(&paths, "selfupdating", "1.0");
        let id = index.cask_id("selfupdating").unwrap();
        assert!(cask(&index, &selfupdating, id, Greedy::default()).is_none());
        assert!(
            cask(
                &index,
                &selfupdating,
                id,
                Greedy {
                    all: true,
                    ..Greedy::default()
                }
            )
            .is_some()
        );
    }
}
