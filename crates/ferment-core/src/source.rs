//! The Ruby source files of formulae and casks, for `cat`, `formula`,
//! `edit` and source builds.
//!
//! Tap packages live in their tap's git checkout. homebrew/core and
//! homebrew/cask come from the JSON API, which carries no Ruby; like brew's
//! `Homebrew::API::Formula.source_download`, ferment fetches the file from
//! `raw.githubusercontent.com/<tap>/<tap_git_head>/<ruby_source_path>`,
//! checks the API's `ruby_source_checksum`, and keeps it under
//! `<cache>/api-source/<tap>/<git head>/`. A local checkout of the official
//! tap is used when one exists.

use crate::config::Config;
use crate::index::{CaskId, FormulaId, Index};
use anyhow::{Context as _, Result, anyhow, bail};
use sha2::Digest as _;
use std::path::{Path, PathBuf};

/// The local path of a core formula's Ruby file, downloading it if needed.
pub fn core_formula(config: &Config, index: &Index, id: FormulaId) -> Result<PathBuf> {
    let name = index.formula_name(id);
    let record = index.formula_record(id)?;
    let shard = if name.starts_with("lib") {
        "lib".to_owned()
    } else {
        name.chars().next().map(String::from).unwrap_or_default()
    };
    let path = format!("Formula/{shard}/{name}.rb");
    let checksum = record.ruby_source_checksum.ok_or_else(|| {
        anyhow!("{name}: the API data has no source checksum. Run `fm update` and try again")
    })?;
    fetch(
        config,
        "Homebrew/homebrew-core",
        &index.meta.formula_tap_git_head,
        &path,
        &checksum,
    )
}

/// The local path of a core cask's Ruby file, downloading it if needed.
pub fn core_cask(config: &Config, index: &Index, id: CaskId) -> Result<PathBuf> {
    let token = index.cask_token(id);
    let record = index.cask_record(id)?;
    let path = record
        .ruby_source_path
        .clone()
        .unwrap_or_else(|| format!("Casks/{}/{token}.rb", token.chars().next().unwrap_or('_')));
    let checksum = record
        .ruby_source_checksum
        .as_ref()
        .and_then(|sum| sum.get(":sha256").or_else(|| sum.get("sha256")))
        .and_then(|sum| sum.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            anyhow!("{token}: the API data has no source checksum. Run `fm update` and try again")
        })?;
    fetch(
        config,
        "Homebrew/homebrew-cask",
        &index.meta.cask_tap_git_head,
        &path,
        &checksum,
    )
}

/// A file of an official tap at `git_head`: the local checkout when it has
/// the same content, else the API source cache, else a verified download.
fn fetch(config: &Config, tap: &str, git_head: &str, path: &str, sha256: &str) -> Result<PathBuf> {
    if path.starts_with('/') || path.split('/').any(|part| part == ".." || part.is_empty()) {
        bail!(
            "the API source path {path} is not a relative path inside the tap. Run `fm update` and try again"
        );
    }
    let matches = |file: &Path| {
        std::fs::read(file).is_ok_and(|bytes| hex(&sha2::Sha256::digest(&bytes)) == sha256)
    };
    let local = config
        .paths
        .taps()
        .join(tap.to_ascii_lowercase())
        .join(path);
    if matches(&local) {
        return Ok(local);
    }
    let head = if git_head.is_empty() {
        "HEAD"
    } else {
        git_head
    };
    let cached = config
        .paths
        .cache
        .join("api-source")
        .join(tap)
        .join(head)
        .join(path);
    if matches(&cached) {
        return Ok(cached);
    }
    let url = format!("https://raw.githubusercontent.com/{tap}/{head}/{path}");
    let bytes = crate::runtime()?.block_on(async {
        let response = crate::http::client()?
            .get(&url)
            .send()
            .await
            .with_context(|| format!("download {url}"))?
            .error_for_status()
            .with_context(|| format!("download {url}"))?;
        anyhow::Ok(
            response
                .bytes()
                .await
                .with_context(|| format!("read {url}"))?,
        )
    })?;
    let actual = hex(&sha2::Sha256::digest(&bytes));
    if actual != sha256 {
        bail!(
            "{url} has SHA256 {actual}, but the API data expects {sha256}. Run `fm update` to refresh the API data and try again"
        );
    }
    if let Some(parent) = cached.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    crate::store::write_atomic(&cached, &bytes)?;
    Ok(cached)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
