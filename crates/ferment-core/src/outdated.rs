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
//! (the installed app may have updated itself past the receipt).

use crate::api::CaskRecord;
use crate::cask::{artifacts, installer, state};
use crate::index::{CaskId, FormulaId, Index, cask_flags, formula_flags};
use crate::query::installed::{InstalledCask, Rack};
use crate::version::{PkgVersion, Version};
use std::cmp::Ordering;
use std::path::Path;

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

/// Read the app actually installed by the cask, including a custom target
/// or appdir. A missing receipt is not evidence that an app is current.
fn app_versions(metadata: &Path, record: &CaskRecord, greedy: bool) -> Option<(String, String)> {
    // A previous app cannot establish the version of a new package or
    // multi-app distribution, even if its version happens to match.
    let mut apps = record.raw_artifacts.iter().filter(|a| a[0] == ":app");
    let source = apps.next()?[1][0].as_str()?;
    if apps.next().is_some()
        || record
            .raw_artifacts
            .iter()
            .any(|a| a[0] == ":pkg" || a[0] == ":installer")
    {
        return None;
    }
    let appdir = state::read_config_at(metadata)
        .map(|saved| saved.dir("appdir"))
        .unwrap_or_else(|| crate::cask::appdir().into());
    let bundle = if let Some(receipt) = state::read_receipt_at(metadata) {
        let list = state::receipt_artifacts(&receipt)?;
        let mut apps = list.iter().filter(|artifact| artifact.key == "app");
        let app = apps.next()?;
        if apps.next().is_some() {
            return None;
        }
        let name = match app.target() {
            Some(target) => crate::cask::record::expand_tilde(target, &crate::cask::home()),
            None => Path::new(app.source().ok()?).file_name()?.into(),
        };
        appdir.join(name)
    } else if !greedy {
        // Keep the non-greedy check for old installations without a receipt.
        appdir.join(Path::new(source).file_name()?)
    } else {
        return None;
    };
    if cfg!(target_os = "macos") {
        return artifacts::bundle_versions(&bundle);
    }
    // Keep XML readable on platforms without plutil.
    let text = std::fs::read_to_string(bundle.join("Contents/Info.plist")).ok()?;
    let field = |key| crate::services::plist_string(&text, key).unwrap_or_default();
    Some((
        field("CFBundleShortVersionString"),
        field("CFBundleVersion"),
    ))
}

fn plain_version(s: &str) -> bool {
    s.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Only order plain numeric versions with matching component counts.
/// A prerelease string like `1.0 EAP 1` may sort above the release.
fn comparable(left: &str, right: &str) -> bool {
    plain_version(left)
        && plain_version(right)
        && left.split('.').count() == right.split('.').count()
}

/// A CSV cask may list alternative builds of the same release. Matching
/// any one suffices, but an upgrade requires being behind all of them.
fn compare_builds(build: &str, builds: &str) -> Option<Ordering> {
    if builds.split(',').any(|value| value == build) {
        return Some(Ordering::Equal);
    }
    // Some apps prefix the numeric build with a product code.
    let build = build
        .split_once('-')
        .filter(|(prefix, _)| !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_uppercase()))
        .map_or(build, |(_, number)| number);
    let mut result = Some(Ordering::Less);
    for candidate in builds.split(',') {
        if !comparable(build, candidate) {
            result = None;
            continue;
        }
        let order = Version::new(build).compare(&Version::new(candidate));
        if order != Ordering::Less {
            return Some(order);
        }
    }
    result
}

/// Compare the bundle to the cask, not to its stale receipt. An ambiguous
/// result must not suppress a greedy upgrade.
fn compare_bundle(installed: &str, current: &str, short: &str, build: &str) -> Option<Ordering> {
    let valid = |s: &str| !matches!(s, "" | "0" | "0.0");
    if (valid(short) && short == current) || (valid(build) && build == current) {
        return Some(Ordering::Equal);
    }
    if !valid(short) {
        return None;
    }
    if valid(build) && current == format!("{short}-{build}") {
        return Some(Ordering::Equal);
    }
    // Some casks are versioned by build number alone. An unrelated
    // marketing version must not hide a pending build update.
    if build == installed && comparable(build, current) {
        return Some(Version::new(build).compare(&Version::new(current)));
    }
    let mut parts = current.splitn(2, ',');
    let release = parts.next()?;
    let order = Version::new(short).compare(&Version::new(release));
    if short == release
        || (order == Ordering::Equal && plain_version(short) && plain_version(release))
    {
        return match parts.next() {
            Some(builds) if valid(build) => compare_builds(build, builds),
            Some(_) => None,
            None => Some(Ordering::Equal),
        };
    }
    // A self-update can move the build past the receipt. When the build
    // still trails a single version, a larger marketing number is inconclusive.
    if order.is_gt()
        && valid(build)
        && comparable(build, current)
        && Version::new(build).compare(&Version::new(current)).is_lt()
    {
        return None;
    }
    let recorded = installed.split(',').next()?;
    (order == Ordering::Less || (comparable(short, release) && comparable(recorded, release)))
        .then_some(order)
}

/// Greedy flags include casks whose bundle version is unknown. They do
/// not force reinstalling an app that has already updated itself.
pub(crate) fn auto_updates_outdated(
    metadata: &Path,
    installed: &str,
    record: Option<&CaskRecord>,
    greedy: bool,
) -> bool {
    // A language variation can opt out of the top-level auto_updates setting.
    if record.is_some_and(|record| record.auto_updates != Some(true)) {
        return true;
    }
    if !greedy && std::env::var_os("HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS").is_some() {
        return false;
    }
    let comparison = record.and_then(|record| {
        let (short, build) = app_versions(metadata, record, greedy)?;
        compare_bundle(installed, record.version(), short.trim(), build.trim())
    });
    comparison.map_or(greedy, Ordering::is_lt)
}

/// The outdated entry of an installed cask, or `None` when current.
pub fn cask(
    index: &Index,
    installed: &InstalledCask,
    id: CaskId,
    greedy: Greedy,
) -> Option<Outdated> {
    let flags = index.cask_flags(id);
    if flags & cask_flags::DISABLED != 0 {
        return None;
    }
    // The installed caskfile lives under .metadata/<version>/<timestamp>.
    let metadata = installed.metadata_dir.parent()?.parent()?;
    let (current, record) = installer::indexed_target(index, id, metadata, None);
    if current == "latest" || installed.version == current {
        return None;
    }
    let outdated = flags & cask_flags::AUTO_UPDATES == 0
        || auto_updates_outdated(
            metadata,
            &installed.version,
            record.as_ref(),
            greedy.all || greedy.auto_updates,
        );
    outdated.then(|| Outdated {
        name: installed.token.clone(),
        installed_versions: vec![installed.version.clone()],
        current_version: current,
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
    fn self_updates_compare_release_and_build_in_the_casks_version_scheme() {
        use Ordering::{Equal, Greater, Less};
        for (current, short, build, expected) in [
            ("2.0", "2.0", "12", Some(Equal)),
            ("2.0.0", "2.0", "12", Some(Equal)),
            ("12", "1.0", "12", Some(Equal)),
            ("2.0-12", "2.0", "12", Some(Equal)),
            ("2.0,12", "2.0", "12", Some(Equal)),
            ("2.0,12", "2.0", "11", Some(Less)),
            ("2.0,12", "2.0", "13", Some(Greater)),
            ("2.0,12", "3.0", "13", Some(Greater)),
            ("2.0,12,14", "2.0", "AB-12", Some(Equal)),
            ("2.0,12,14", "2.0", "10", Some(Less)),
            ("2.0,12", "2.0", "", None),
            ("2.0,12", "2.0", "0", None),
            ("2.0,12", "2.0", "12.1", None),
            ("2.0", "0.0", "0", None),
            ("2.0", "1.9", "23", Some(Less)),
            ("2.0", "2.1", "23", Some(Greater)),
            ("2.0", "2.0 EAP 1", "23", None),
            ("2.0", "2.0.1", "23", None),
        ] {
            assert_eq!(
                compare_bundle("1.0", current, short, build),
                expected,
                "{current} vs {short} ({build})"
            );
        }
        assert_eq!(compare_bundle("100", "2.0", "3.0", "101"), None);
        assert_eq!(compare_bundle("41", "42", "2026", "41"), Some(Less));
        // The build has advanced past the receipt. The marketing year alone
        // cannot establish whether this app is up to date.
        assert_eq!(compare_bundle("41", "43", "2026", "42"), None);
        assert_eq!(compare_bundle("41", "43", "2026", "43"), Some(Equal));
        assert_eq!(compare_bundle("41", "43", "2026", "44"), Some(Greater));
        assert_eq!(compare_bundle("41,1", "43,3", "44", "2"), Some(Greater));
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
