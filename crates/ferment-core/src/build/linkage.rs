//! Linkage of a keg built from source: a port of brew's
//! `Keg#fix_dynamic_linkage` (`extend/os/mac/keg_relocate.rb`) and
//! `relativize_prefix_symlinks!`.

use crate::config::Config;
use anyhow::{Context as _, Result};
use ferment_reloc::{MH_BUNDLE, MH_DYLIB, MH_EXECUTE, PathCmd, PathEdit};
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// Every file under `dir` (not following symlinks), and every symlink.
fn walk(dir: &Path, files: &mut Vec<PathBuf>, links: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_symlink() => links.push(path),
            Ok(kind) if kind.is_dir() => walk(&path, files, links),
            Ok(_) => files.push(path),
            Err(_) => {}
        }
    }
}

/// Make absolute symlinks into the prefix or the cellar relative.
fn relativize_symlinks(config: &Config, links: &[PathBuf]) -> Result<()> {
    let prefix = &config.paths.prefix;
    let cellar = &config.paths.cellar;
    for link in links {
        let Ok(target) = std::fs::read_link(link) else {
            continue;
        };
        if !target.is_absolute() || !(target.starts_with(cellar) || target.starts_with(prefix)) {
            continue;
        }
        let parent = link.parent().unwrap_or(Path::new("/"));
        let relative = crate::link::relative_path(parent, &target);
        std::fs::remove_file(link).with_context(|| format!("replace {}", link.display()))?;
        std::os::unix::fs::symlink(&relative, link)
            .with_context(|| format!("link {} to {}", link.display(), relative.display()))?;
    }
    Ok(())
}

/// Fix the install names and rpaths of the Mach-O files of a freshly built
/// keg as brew does: dylib ids become `opt` paths, relative or build-tree
/// references point at the keg, Cellar rpaths become `opt` paths, and
/// duplicate or build-tree rpaths go. Changed files are signed again.
pub fn fix_dynamic_linkage(config: &Config, keg: &Path, name: &str) -> Result<()> {
    let mut files = Vec::new();
    let mut links = Vec::new();
    walk(keg, &mut files, &mut links);
    relativize_symlinks(config, &links)?;
    if !config.platform.is_macos() {
        return Ok(());
    }
    let prefix = config.paths.prefix.to_string_lossy().into_owned();
    let cellar = config.paths.cellar.to_string_lossy().into_owned();
    let temp = config.paths.temp.to_string_lossy().into_owned();
    let temp_real = std::fs::canonicalize(&config.paths.temp)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| temp.clone());
    let in_build_tree = |name: &str| {
        (temp == "/private/tmp" && name.starts_with("/tmp/"))
            || name.starts_with(&temp)
            || name.starts_with(&temp_real)
    };
    let opt_record = config.paths.opt().join(name);
    let lib = keg.join("lib");
    let libexec_lib = keg.join("libexec/lib");
    let keg_text = keg.to_string_lossy().into_owned();
    // `<cellar>/<formula>/<version>...` -> `<prefix>/opt/<formula>...`
    let opt_name_for = |path: &str| -> String {
        if !path.starts_with(&prefix) || path.starts_with(&keg_text) {
            return path.to_owned();
        }
        let Some(rest) = path.strip_prefix(&format!("{cellar}/")) else {
            return path.to_owned();
        };
        let mut parts = rest.splitn(3, '/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(formula), Some(_version), tail) if !formula.is_empty() => match tail {
                Some(tail) => format!("{prefix}/opt/{formula}/{tail}"),
                None => format!("{prefix}/opt/{formula}"),
            },
            _ => path.to_owned(),
        }
    };
    let find_dylib = |bad: &str| -> Option<PathBuf> {
        let suffix = match bad.find(".framework/") {
            Some(at) => {
                let start = bad[..at].rfind('/').map_or(0, |slash| slash + 1);
                &bad[start..]
            }
            None => bad.rsplit('/').next().unwrap_or(bad),
        };
        let mut found = Vec::new();
        walk(&lib, &mut found, &mut Vec::new());
        found
            .into_iter()
            .find(|path| path.to_string_lossy().ends_with(&format!("/{suffix}")))
    };
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut signed: Vec<PathBuf> = Vec::new();
    for file in &files {
        let Ok(meta) = std::fs::metadata(file) else {
            continue;
        };
        let mut head = [0u8; 64];
        let Ok(read) = std::fs::File::open(file).and_then(|mut f| {
            use std::io::Read as _;
            f.read(&mut head)
        }) else {
            continue;
        };
        if ferment_reloc::classify(&head[..read]) != ferment_reloc::FileKind::MachO
            || !seen_inodes.insert((meta.dev(), meta.ino()))
        {
            continue;
        }
        let dirname = file.parent().unwrap_or(keg);
        let relative_dir = dirname.strip_prefix(keg).unwrap_or(Path::new(""));
        let mut rpaths: Vec<Vec<u8>> = Vec::new();
        let _ = ferment_reloc::edit_macho_file(file, &mut |_, kind, old| {
            if kind == PathCmd::Rpath {
                rpaths.push(old.to_vec());
            }
            PathEdit::Keep
        });
        let mut kept_rpaths: Vec<Vec<u8>> = Vec::new();
        let fixed = |filetype: u32, bad: &str| -> String {
            if let Some(rest) = bad.strip_prefix("@@HOMEBREW_PREFIX@@") {
                return format!("{prefix}{rest}");
            }
            if let Some(rest) = bad.strip_prefix("@@HOMEBREW_CELLAR@@") {
                return format!("{cellar}{rest}");
            }
            let library = filetype == MH_DYLIB || filetype == MH_BUNDLE;
            if library && dirname.join(bad).exists() {
                return format!("@loader_path/{bad}");
            }
            if filetype == MH_EXECUTE && lib.join(bad).exists() {
                return lib.join(bad).to_string_lossy().into_owned();
            }
            if filetype == MH_EXECUTE && libexec_lib.join(bad).exists() {
                return libexec_lib.join(bad).to_string_lossy().into_owned();
            }
            if let Some(found) = find_dylib(bad) {
                return found.to_string_lossy().into_owned();
            }
            crate::ui::warn(&format!("Could not fix {bad} in {}", file.display()));
            bad.to_owned()
        };
        let outcome = ferment_reloc::edit_macho_file(file, &mut |filetype, kind, old| {
            let text = String::from_utf8_lossy(old).into_owned();
            let variable = text.starts_with("@loader_path")
                || text.starts_with("@executable_path")
                || text.starts_with("@rpath");
            let new = match kind {
                PathCmd::Id => {
                    // Swift runtime ids stay; brew also keeps `@rpath` ids of
                    // `preserve_rpath` formulae, which fm records as plain names.
                    if text.starts_with("/usr/lib/swift/libswift") {
                        return PathEdit::Keep;
                    }
                    let base = text.rsplit('/').next().unwrap_or(&text);
                    opt_record
                        .join(relative_dir)
                        .join(base)
                        .to_string_lossy()
                        .into_owned()
                }
                PathCmd::Load if variable => return PathEdit::Keep,
                PathCmd::Load if text.starts_with('/') && !in_build_tree(&text) => {
                    return PathEdit::Keep;
                }
                PathCmd::Load => fixed(filetype, &text),
                PathCmd::Rpath => {
                    let duplicate = rpaths
                        .iter()
                        .filter(|other| other.as_slice() == old)
                        .count()
                        > 1;
                    if in_build_tree(&text)
                        || (duplicate && kept_rpaths.iter().any(|kept| kept == old))
                    {
                        return PathEdit::Delete;
                    }
                    kept_rpaths.push(old.to_vec());
                    if variable {
                        return PathEdit::Keep;
                    }
                    opt_name_for(&text)
                }
            };
            if new.as_bytes() == old {
                PathEdit::Keep
            } else {
                PathEdit::Replace(new.into_bytes())
            }
        });
        match outcome {
            Ok(outcome) if outcome.needs_signing => signed.push(file.clone()),
            Ok(_) => {}
            // Not a Mach-O file after all (a Java class starts with the fat magic too).
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {}
            Err(error) => crate::ui::warn(&format!(
                "Could not fix the linkage of {}: {error}",
                file.display()
            )),
        }
    }
    if !signed.is_empty() {
        ferment_reloc::codesign_adhoc(&signed).context("sign the relinked files")?;
    }
    Ok(())
}
