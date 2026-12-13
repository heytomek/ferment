//! Relocation adapter between the install pipeline and `ferment-reloc`.
//!
//! Until the `ferment-reloc` crate lands (plan fm-0003) this performs only
//! text placeholder replacement, which is enough for `:any_skip_relocation`
//! bottles. Mach-O and ELF linkage are handled by `ferment-reloc`.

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
    /// Paths relative to the keg that the unpacker flagged.
    pub candidates: &'a [PathBuf],
    pub pairs: &'a [(String, String)],
    /// `:any_skip_relocation` bottles get text replacement only.
    pub skip_linkage: bool,
}

/// Relocate one keg. Returns keg-relative files whose text changed.
pub fn relocate(job: &KegRelocation<'_>) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for relative in job.candidates {
        let path = job.keg.join(relative);
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let head = &bytes[..bytes.len().min(8192)];
        if memchr::memchr(0, head).is_some() {
            // Binary files need ferment-reloc's Mach-O/ELF rewriting.
            continue;
        }
        let mut text = bytes.clone();
        for (from, to) in job.pairs {
            if memchr::memmem::find(&text, from.as_bytes()).is_some() {
                let replaced = String::from_utf8_lossy(&text).replace(from.as_str(), to);
                text = replaced.into_bytes();
            }
        }
        if text != bytes {
            let permissions = std::fs::metadata(&path)?.permissions();
            crate::store::write_atomic(&path, &text)?;
            std::fs::set_permissions(&path, permissions)?;
            changed.push(relative.to_string_lossy().into_owned());
        }
    }
    let _ = job.skip_linkage;
    Ok(changed)
}
