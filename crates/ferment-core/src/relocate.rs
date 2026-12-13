//! Relocation adapter between the install pipeline and `ferment-reloc`.
//!
//! Computes the placeholder replacements for this installation and hands
//! each keg to `ferment_reloc::relocate_keg` (Mach-O, ELF, text, signing).

use crate::config::Config;
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// The placeholder pairs for this installation, longest placeholder first.
pub fn replacements(config: &Config, runtime_deps: &[String]) -> Vec<(String, String)> {
    let paths = &config.paths;
    let prefix = paths.prefix.to_string_lossy().into_owned();
    let repository = paths.repository.to_string_lossy().into_owned();
    let perl = if runtime_deps.iter().any(|dep| dep == "perl") || !config.platform.is_macos() {
        format!("{prefix}/opt/perl/bin/perl")
    } else {
        "/usr/bin/perl".to_owned()
    };
    let mut pairs = vec![
        ("@@HOMEBREW_REPOSITORY@@".to_owned(), repository.clone()),
        (
            "@@HOMEBREW_LIBRARY@@".to_owned(),
            format!("{repository}/Library"),
        ),
        ("@@HOMEBREW_PREFIX@@".to_owned(), prefix.clone()),
        (
            "@@HOMEBREW_CELLAR@@".to_owned(),
            paths.cellar.to_string_lossy().into_owned(),
        ),
        ("@@HOMEBREW_PERL@@".to_owned(), perl),
    ];
    if let Some(java) = runtime_deps
        .iter()
        .find(|dep| *dep == "openjdk" || dep.starts_with("openjdk@"))
    {
        let home = if config.platform.is_macos() {
            format!("{prefix}/opt/{java}/libexec/openjdk.jdk/Contents/Home")
        } else {
            format!("{prefix}/opt/{java}/libexec")
        };
        pairs.push(("@@HOMEBREW_JAVA@@".to_owned(), home));
    }
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    pairs
}

/// What relocation needs to know about one keg.
pub struct KegRelocation<'a> {
    pub keg: &'a Path,
    pub name: &'a str,
    /// Paths relative to the keg that the unpacker flagged.
    pub candidates: &'a [PathBuf],
    pub pairs: &'a [(String, String)],
    /// `:any_skip_relocation` bottles get text replacement only.
    pub skip_linkage: bool,
    /// `(built prefix, our prefix)` for path-cellar bottles poured elsewhere.
    pub build_prefix: Option<(String, String)>,
}

/// Relocate one keg with `ferment-reloc`. Returns keg-relative files whose
/// contents changed, for the receipt's `changed_files`.
pub fn relocate(config: &Config, job: &KegRelocation<'_>) -> Result<Vec<String>> {
    if job.candidates.is_empty() {
        return Ok(Vec::new());
    }
    let replacements = ferment_reloc::Replacements::new(job.pairs.to_vec());
    let options = ferment_reloc::KegOptions {
        prefix: config.paths.prefix.clone(),
        skip_linkage: job.skip_linkage,
        build_prefix: job.build_prefix.clone(),
        sign: config.platform.is_macos(),
        keg_is_gcc: job.name == "gcc" || job.name.starts_with("gcc@"),
        keg_is_glibc: job.name == "glibc" || job.name.starts_with("glibc@"),
    };
    let report = ferment_reloc::relocate_keg(job.keg, job.candidates, &replacements, &options)
        .with_context(|| format!("relocate {}", job.name))?;
    for (path, reason) in &report.skipped {
        crate::ui::warn(&format!(
            "{}: left {} unrelocated ({reason})",
            job.name,
            path.display()
        ));
    }
    Ok(report
        .changed_files
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}
