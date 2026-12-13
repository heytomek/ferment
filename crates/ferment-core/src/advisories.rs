//! Homebrew's vulnerability advisories: `api/advisories.json` from
//! formulae.brew.sh (OSV records keyed by formula name).
//!
//! The 80 MB file is downloaded with gzip and an ETag into
//! `$HOMEBREW_CACHE/api/advisories.json`. A small side index
//! (`advisories.index.json`) maps each formula to the byte range of its
//! records, so a check reads and parses only the installed formulae's
//! records. The index is rebuilt when the file's size or mtime changes.

use crate::config::Config;
use crate::version::compare_pkg_versions;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Read as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn file_path(config: &Config) -> PathBuf {
    config.paths.api_cache().join("advisories.json")
}

fn index_path(config: &Config) -> PathBuf {
    config.paths.api_cache().join("advisories.index.json")
}

fn etag_path(config: &Config) -> PathBuf {
    config.paths.api_cache().join("advisories.json.etag")
}

/// Size and mtime (ns) of the advisories file, to detect a replaced file.
fn fingerprint(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((
        meta.len(),
        meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64,
    ))
}

/// Whether the cached file is missing or older than
/// `HOMEBREW_API_AUTO_UPDATE_SECS` (default 450 seconds, like brew's API
/// files). `HOMEBREW_NO_AUTO_UPDATE` keeps an existing file.
pub fn needs_refresh(config: &Config) -> bool {
    let Ok(modified) = std::fs::metadata(file_path(config)).and_then(|meta| meta.modified()) else {
        return true;
    };
    if std::env::var_os("HOMEBREW_NO_AUTO_UPDATE").is_some()
        || std::env::var_os("FERMENT_NO_AUTO_UPDATE").is_some()
    {
        return false;
    }
    let seconds = std::env::var("HOMEBREW_API_AUTO_UPDATE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(450u64);
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age > Duration::from_secs(seconds))
}

/// Download `advisories.json` when it changed (conditional GET with the
/// stored ETag), then rebuild the side index. Returns `true` when a new file
/// was written.
pub async fn refresh(config: &Config) -> Result<bool> {
    let url = format!("{}/advisories.json", crate::store::api_domain());
    let path = file_path(config);
    let client = crate::http::client()?;
    let mut request = client.get(&url).header("Accept-Encoding", "gzip");
    if path.exists()
        && let Ok(etag) = std::fs::read_to_string(etag_path(config))
        && !etag.trim().is_empty()
    {
        request = request.header("If-None-Match", etag.trim());
    }
    let response = request.send().await.with_context(|| {
        format!("download the advisory database from {url}. Check your network or proxy settings (HTTPS_PROXY), or set HOMEBREW_API_DOMAIN to a mirror")
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        // Restart the refresh interval and keep the index valid.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .with_context(|| format!("update the modification time of {}", path.display()))?;
        if let Ok(bytes) = std::fs::read(index_path(config))
            && let Ok(mut index) = serde_json::from_slice::<SideIndex>(&bytes)
        {
            index.source = fingerprint(&path).unwrap_or_default();
            crate::store::write_atomic(&index_path(config), &serde_json::to_vec(&index)?)?;
        }
        return Ok(false);
    }
    if !status.is_success() {
        bail!(
            "{url} returned HTTP {status}. Try again later, or set HOMEBREW_API_DOMAIN to a mirror that serves advisories.json"
        );
    }
    let gzipped = response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .await
        .with_context(|| format!("read the response from {url}"))?;
    let config = config.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let bytes = if gzipped {
            let mut decoded = Vec::with_capacity(body.len() * 4);
            flate2::read::MultiGzDecoder::new(&body[..])
                .read_to_end(&mut decoded)
                .with_context(|| format!("decompress the gzip response from {url}"))?;
            decoded
        } else {
            body.to_vec()
        };
        // Validate before replacing a good file.
        let index = SideIndex::build(&bytes, (0, 0))?;
        let path = file_path(&config);
        crate::store::write_atomic(&path, &bytes)?;
        let index = SideIndex {
            source: fingerprint(&path).unwrap_or_default(),
            ..index
        };
        crate::store::write_atomic(&index_path(&config), &serde_json::to_vec(&index)?)?;
        match etag {
            Some(etag) => crate::store::write_atomic(&etag_path(&config), etag.as_bytes())?,
            None => {
                let _ = std::fs::remove_file(etag_path(&config));
            }
        }
        Ok(())
    })
    .await
    .context("the advisory index task stopped unexpectedly")??;
    Ok(true)
}

/// Byte ranges of each formula's record array inside `advisories.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SideIndex {
    source: (u64, u64),
    count: u64,
    formulae: HashMap<String, (u64, u64)>,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    meta: Option<&'a RawValue>,
    #[serde(borrow)]
    advisories: HashMap<Cow<'a, str>, &'a RawValue>,
}

impl SideIndex {
    fn build(bytes: &[u8], source: (u64, u64)) -> Result<SideIndex> {
        let envelope: Envelope<'_> = serde_json::from_slice(bytes).context(
            "parse advisories.json. The download may be incomplete; delete the file and run `fm vulns` again",
        )?;
        let base = bytes.as_ptr() as usize;
        let formulae = envelope
            .advisories
            .iter()
            .map(|(name, raw)| {
                let start = raw.get().as_ptr() as usize - base;
                (name.to_string(), (start as u64, raw.get().len() as u64))
            })
            .collect();
        let count = envelope
            .meta
            .and_then(|meta| serde_json::from_str::<serde_json::Value>(meta.get()).ok())
            .and_then(|meta| meta.get("count")?.as_u64())
            .unwrap_or(0);
        Ok(SideIndex {
            source,
            count,
            formulae,
        })
    }
}

/// The cached advisory database, opened for lookups.
pub struct Advisories {
    file: std::fs::File,
    index: SideIndex,
}

impl Advisories {
    /// Open the cached file, rebuilding the side index when the file changed.
    pub fn open(config: &Config) -> Result<Advisories> {
        let path = file_path(config);
        let file = std::fs::File::open(&path).with_context(|| {
            format!(
                "open {}. Run `fm vulns` with network access to download it",
                path.display()
            )
        })?;
        let current = fingerprint(&path).unwrap_or_default();
        let cached = std::fs::read(index_path(config))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SideIndex>(&bytes).ok())
            .filter(|index| index.source == current);
        let index = match cached {
            Some(index) => index,
            None => {
                let bytes =
                    std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
                let index = SideIndex::build(&bytes, current)?;
                crate::store::write_atomic(&index_path(config), &serde_json::to_vec(&index)?)?;
                index
            }
        };
        Ok(Advisories { file, index })
    }

    /// Number of records in the database (`meta.count`).
    pub fn count(&self) -> u64 {
        self.index.count
    }

    pub fn covers(&self, formula: &str) -> bool {
        self.index.formulae.contains_key(formula)
    }

    /// Every record for one formula.
    pub fn for_formula(&self, formula: &str) -> Result<Vec<Advisory>> {
        let Some(&(start, len)) = self.index.formulae.get(formula) else {
            return Ok(Vec::new());
        };
        let mut bytes = vec![0u8; len as usize];
        self.file
            .read_exact_at(&mut bytes, start)
            .context("read records from advisories.json")?;
        serde_json::from_slice(&bytes).with_context(|| {
            format!("parse the advisories of {formula}. Delete the cached advisories.json and run `fm vulns` again")
        })
    }
}

/// One OSV record.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Advisory {
    pub id: String,
    pub upstream: Vec<String>,
    pub aliases: Vec<String>,
    pub summary: Option<String>,
    pub details: Option<String>,
    pub severity: Vec<Severity>,
    pub affected: Vec<Affected>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Severity {
    #[serde(rename = "type")]
    pub kind: String,
    pub score: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Reference {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Affected {
    pub package: Package,
    pub ranges: Vec<Range>,
    pub ecosystem_specific: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Package {
    pub ecosystem: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Range {
    #[serde(rename = "type")]
    pub kind: String,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Event {
    pub introduced: Option<String>,
    pub fixed: Option<String>,
    pub last_affected: Option<String>,
}

/// Homebrew version order, with OSV's `"0"` before every version.
fn compare(a: &str, b: &str) -> Ordering {
    match (a == "0", b == "0") {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => compare_pkg_versions(a, b),
    }
}

/// Evaluate one ECOSYSTEM range for `version` (a pkg_version such as
/// `1.81.6_5`). Returns whether it is affected and, if so, the `fixed`
/// version that closes the interval containing it.
pub fn range_affects(events: &[Event], version: &str) -> (bool, Option<String>) {
    enum Kind {
        Introduced,
        Fixed,
        LastAffected,
    }
    let mut sorted: Vec<(&str, Kind)> = events
        .iter()
        .flat_map(|event| {
            [
                event.introduced.as_deref().map(|v| (v, Kind::Introduced)),
                event.fixed.as_deref().map(|v| (v, Kind::Fixed)),
                event
                    .last_affected
                    .as_deref()
                    .map(|v| (v, Kind::LastAffected)),
            ]
        })
        .flatten()
        .collect();
    sorted.sort_by(|a, b| compare(a.0, b.0));
    let mut affected = false;
    let mut fix = None;
    for (at, kind) in sorted {
        let order = compare(version, at);
        match kind {
            Kind::Introduced if order != Ordering::Less => {
                affected = true;
                fix = None;
            }
            Kind::Fixed if order != Ordering::Less => affected = false,
            Kind::Fixed if affected && fix.is_none() => fix = Some(at.to_owned()),
            Kind::LastAffected if order == Ordering::Greater => affected = false,
            _ => {}
        }
    }
    (affected, if affected { fix } else { None })
}

/// One advisory that affects an installed version.
#[derive(Debug, Clone)]
pub struct Finding {
    pub advisory: Advisory,
    /// The version that fixes it, when one exists.
    pub fixed: Option<String>,
}

/// Whether `advisory` affects `formula` at `version`: any ECOSYSTEM range
/// of an `affected` entry for this Homebrew package.
pub fn evaluate(advisory: &Advisory, formula: &str, version: &str) -> Option<Finding> {
    let mut hit = false;
    let mut fixed: Option<String> = None;
    for affected in &advisory.affected {
        if affected.package.ecosystem != "Homebrew" || affected.package.name != formula {
            continue;
        }
        for range in affected
            .ranges
            .iter()
            .filter(|range| range.kind == "ECOSYSTEM")
        {
            let (affects, fix) = range_affects(&range.events, version);
            if affects {
                hit = true;
                // The highest fix across ranges is the one that clears them all.
                if let Some(fix) = fix
                    && fixed
                        .as_deref()
                        .is_none_or(|current| compare(&fix, current) == Ordering::Greater)
                {
                    fixed = Some(fix);
                }
            }
        }
    }
    hit.then(|| Finding {
        advisory: advisory.clone(),
        fixed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(list: &[(&str, &str)]) -> Vec<Event> {
        list.iter()
            .map(|(kind, version)| {
                let v = Some((*version).to_owned());
                match *kind {
                    "introduced" => Event {
                        introduced: v,
                        ..Event::default()
                    },
                    "fixed" => Event {
                        fixed: v,
                        ..Event::default()
                    },
                    _ => Event {
                        last_affected: v,
                        ..Event::default()
                    },
                }
            })
            .collect()
    }

    #[test]
    fn introduced_and_fixed() {
        let range = events(&[("introduced", "0"), ("fixed", "1.2.3")]);
        assert_eq!(range_affects(&range, "1.2.2"), (true, Some("1.2.3".into())));
        assert_eq!(range_affects(&range, "1.2.3"), (false, None));
        assert_eq!(range_affects(&range, "1.10"), (false, None));
    }

    #[test]
    fn revisions_order_after_the_version() {
        let range = events(&[("introduced", "1.81.6"), ("fixed", "1.81.6_6")]);
        assert_eq!(
            range_affects(&range, "1.81.6_5"),
            (true, Some("1.81.6_6".into()))
        );
        assert_eq!(range_affects(&range, "1.81.6_6"), (false, None));
        assert_eq!(range_affects(&range, "1.81.5"), (false, None));
    }

    #[test]
    fn last_affected_is_inclusive_and_open_ranges_stay_affected() {
        let range = events(&[("introduced", "2.0"), ("last_affected", "2.4")]);
        assert_eq!(range_affects(&range, "2.4"), (true, None));
        assert_eq!(range_affects(&range, "2.4.1"), (false, None));
        let open = events(&[("introduced", "2.9.3_1")]);
        assert_eq!(range_affects(&open, "9.0"), (true, None));
        assert_eq!(range_affects(&open, "2.9.3"), (false, None));
    }

    #[test]
    fn several_intervals_in_one_range() {
        let range = events(&[
            ("introduced", "2.0.0"),
            ("fixed", "2.9.3_2"),
            ("introduced", "2.12.3"),
            ("fixed", "2.29.8"),
        ]);
        assert_eq!(range_affects(&range, "2.5"), (true, Some("2.9.3_2".into())));
        assert_eq!(range_affects(&range, "2.10"), (false, None));
        assert_eq!(range_affects(&range, "2.20"), (true, Some("2.29.8".into())));
        assert_eq!(range_affects(&range, "3.0"), (false, None));
    }

    #[test]
    fn evaluate_ors_ranges_and_checks_the_package() {
        let advisory: Advisory = serde_json::from_value(serde_json::json!({
            "id": "BREW-x-CVE-1",
            "upstream": ["CVE-1"],
            "affected": [{
                "package": {"ecosystem": "Homebrew", "name": "x"},
                "ranges": [
                    {"type": "ECOSYSTEM", "events": [{"introduced": "0"}, {"fixed": "1.5"}]},
                    {"type": "ECOSYSTEM", "events": [{"introduced": "1.0"}, {"fixed": "2.0"}]}
                ]
            }]
        }))
        .unwrap();
        let finding = evaluate(&advisory, "x", "1.2").unwrap();
        assert_eq!(finding.fixed.as_deref(), Some("2.0"));
        assert!(evaluate(&advisory, "x", "2.0").is_none());
        assert!(evaluate(&advisory, "y", "1.2").is_none());
    }

    #[test]
    fn side_index_points_at_each_formula() {
        let text = br#"{"meta": {"count": 2}, "advisories": {"a": [{"id": "BREW-a-1"}], "b@c": [{"id": "BREW-b-1"}]}}"#;
        let index = SideIndex::build(text, (1, 2)).unwrap();
        assert_eq!(index.count, 2);
        let (start, len) = index.formulae["a"];
        let slice = &text[start as usize..(start + len) as usize];
        let parsed: Vec<Advisory> = serde_json::from_slice(slice).unwrap();
        assert_eq!(parsed[0].id, "BREW-a-1");
        assert!(index.formulae.contains_key("b@c"));
    }
}
