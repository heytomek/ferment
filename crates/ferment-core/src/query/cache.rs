//! Download cache locations, as `brew --cache <name>` prints them.
//!
//! A file is cached at `$HOMEBREW_CACHE/downloads/<sha256(url)>--<basename>`.
//! For bottles the basename is `<name>--<pkg_version>.<tag>.bottle[.<rebuild>].tar.gz`
//! and the URL is the GitHub Packages blob URL. For casks and source
//! downloads brew asks the server for the file name; ferment never touches
//! the network in read-only commands, so it uses an existing download with
//! the same URL hash when there is exactly one, else the URL's own basename.

use crate::api::{CaskRecord, FormulaRecord};
use crate::config::Paths;
use sha2::{Digest as _, Sha256};
use std::path::PathBuf;

/// `HOMEBREW_BOTTLE_DOMAIN` or GitHub Packages.
pub fn bottle_domain() -> String {
    std::env::var("HOMEBREW_BOTTLE_DOMAIN")
        .ok()
        .filter(|domain| !domain.is_empty())
        .unwrap_or_else(|| "https://ghcr.io/v2/homebrew/core".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

/// The bottle tag a record's bottle was built for: its `bottle_tag`
/// (`all`, an older macOS) or the platform tag.
pub fn bottle_tag(record: &FormulaRecord, platform_tag: &str) -> String {
    record.bottle_tag.as_deref().map_or_else(
        || platform_tag.to_owned(),
        |tag| tag.trim_start_matches(':').to_owned(),
    )
}

/// The blob URL of a bottle on GitHub Packages; `@` becomes `/` and `+`
/// becomes `x` in the image name.
pub fn bottle_url(name: &str, checksum: &str) -> String {
    format!(
        "{}/{}/blobs/sha256:{checksum}",
        bottle_domain(),
        name.replace('@', "/").replace('+', "x")
    )
}

fn hex_sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `downloads/<sha256(url)>--<basename>`, or the one existing download
/// whose name starts with that hash (brew's `cached_location`).
fn cached_location(paths: &Paths, url: &str, basename: &str) -> PathBuf {
    let prefix = format!("{}--", hex_sha256(url));
    let downloads = paths.downloads();
    if let Ok(entries) = std::fs::read_dir(&downloads) {
        let found: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&prefix) && !name.ends_with(".incomplete")
            })
            .map(|entry| entry.path())
            .collect();
        if let [only] = found.as_slice() {
            return only.clone();
        }
    }
    let safe: String = basename
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '/')
        .collect();
    downloads.join(format!("{prefix}{safe}"))
}

/// Where the bottle of a formula is cached, or `None` without a bottle.
pub fn bottle_path(
    paths: &Paths,
    name: &str,
    record: &FormulaRecord,
    platform_tag: &str,
) -> Option<PathBuf> {
    let checksum = record.bottle_checksum.as_deref()?;
    let rebuild = if record.bottle_rebuild > 0 {
        format!(".{}", record.bottle_rebuild)
    } else {
        String::new()
    };
    let basename = format!(
        "{name}--{}.{}.bottle{rebuild}.tar.gz",
        record.pkg_version(),
        bottle_tag(record, platform_tag)
    );
    Some(cached_location(
        paths,
        &bottle_url(name, checksum),
        &basename,
    ))
}

/// Where the source archive of a formula is cached.
pub fn source_path(paths: &Paths, record: &FormulaRecord) -> Option<PathBuf> {
    let url = record.source_url()?;
    Some(cached_location(paths, url, &parse_basename(url)))
}

/// Where a cask's download is cached.
pub fn cask_path(paths: &Paths, record: &CaskRecord) -> Option<PathBuf> {
    let url = record.url()?;
    Some(cached_location(paths, url, &parse_basename(url)))
}

fn percent_decode(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16);
        match bytes[at] {
            b'%' if at + 2 < bytes.len() => match (hex(bytes[at + 1]), hex(bytes[at + 2])) {
                (Some(high), Some(low)) => {
                    out.push((high * 16 + low) as u8);
                    at += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' if plus_is_space => out.push(b' '),
            other => out.push(other),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// brew's `Pathname#extname`: double archive extensions, no extension for
/// a trailing version number.
fn extname(basename: &str) -> &str {
    for archive in ["tar", "cpio", "pax"] {
        for compression in ["gz", "bz2", "lz", "xz", "zst", "Z"] {
            let ext = format!(".{archive}.{compression}");
            if basename.ends_with(&ext) {
                return &basename[basename.len() - ext.len()..];
            }
        }
    }
    let version_tail = regex::Regex::new(r"\b\d+\.\d+[^.]*\z").expect("valid regex");
    if version_tail.is_match(basename) && !basename.ends_with(".7z") {
        return "";
    }
    match basename.rfind('.') {
        Some(0) | None => "",
        Some(dot) => &basename[dot..],
    }
}

/// brew's `parse_basename`: the last path or query component that has an
/// extension, else the last path component.
pub fn parse_basename(url: &str) -> String {
    let (without_fragment, _) = url.split_once('#').unwrap_or((url, ""));
    let (path_part, query) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    let path = path_part.split_once("://").map_or(path_part, |(_, rest)| {
        rest.split_once('/').map_or("", |(_, path)| path)
    });
    let mut components: Vec<String> = path
        .split('/')
        .map(|part| percent_decode(part, false))
        .filter(|part| !part.is_empty())
        .collect();
    let disposition =
        regex::Regex::new(r#"(?i)attachment;\s*filename=(["']?)(.+)"#).expect("valid regex");
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value, true);
        if percent_decode(key, true) == "response-content-disposition"
            && let Some(found) = disposition.captures(&value)
        {
            let quote = found.get(1).map_or("", |m| m.as_str());
            let name = found.get(2).map_or("", |m| m.as_str());
            let name = name.strip_suffix(quote).unwrap_or(name);
            return name.rsplit('/').next().unwrap_or(name).to_owned();
        }
        components.push(value);
    }
    for component in components.iter().rev() {
        let basename = component.rsplit('/').next().unwrap_or(component);
        if !extname(basename).is_empty() {
            return basename.to_owned();
        }
    }
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(url)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basenames_follow_brew() {
        assert_eq!(
            parse_basename(
                "https://download-installer.cdn.mozilla.net/pub/firefox/releases/162.0/mac/en-US/Firefox%20162.0.dmg"
            ),
            "Firefox 162.0.dmg"
        );
        assert_eq!(
            parse_basename(
                "https://www.apache.org/dyn/closer.lua?path=directory/studio/2.0.0/Apache-2.0.0-macosx.dmg"
            ),
            "Apache-2.0.0-macosx.dmg"
        );
        assert_eq!(
            parse_basename("https://example.com/foo-1.0.tar.gz"),
            "foo-1.0.tar.gz"
        );
        assert_eq!(extname("dmd-2.114"), "");
    }

    #[test]
    fn bottle_urls_rename_versioned_images() {
        assert!(bottle_url("python@3.13", "ab").ends_with("/python/3.13/blobs/sha256:ab"));
        assert!(bottle_url("libsigc++", "ab").ends_with("/libsigcxx/blobs/sha256:ab"));
    }
}
