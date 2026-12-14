//! `uninstall` and `autoremove`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::cellar::{self, Keg};
use ferment_core::config::Paths;
use ferment_core::{install, link, ui};
use std::collections::{HashMap, HashSet};

/// brew's `to_sentence`: "a", "a and b", "a, b and c".
fn sentence(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Remove one keg the way brew's `Keg#uninstall` does.
pub fn remove_keg(paths: &Paths, keg: &Keg, quiet: bool) -> Result<()> {
    if !quiet {
        let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
        ui::say(format_args!(
            "Uninstalling {}... ({})",
            shown.display(),
            cellar::abv(&keg.path)
        ));
    }
    link::unlink(paths, keg, false)?;
    // Captured before the receipt goes with the keg.
    let aliases: Vec<String> = keg
        .receipt()
        .and_then(|receipt| receipt.aliases)
        .unwrap_or_default()
        .into_iter()
        .filter(|alias| !alias.contains('/') && alias != "." && alias != "..")
        .collect();
    install::make_writable_and_remove(&keg.path).map_err(|error| {
        anyhow!(
            "Could not remove {} keg! Do so manually:\n  sudo rm -rf {}\n({error})",
            keg.name,
            keg.path.display()
        )
    })?;
    let rack = paths.cellar.join(&keg.name);
    let _ = std::fs::remove_dir(&rack);
    if cellar::opt_version(paths, &keg.name).as_deref() == Some(keg.version.as_str()) {
        let _ = std::fs::remove_file(paths.opt().join(&keg.name));
    }
    if cellar::linked_version(paths, &keg.name).as_deref() == Some(keg.version.as_str()) {
        let _ = std::fs::remove_file(paths.linked().join(&keg.name));
    }
    if !rack.exists() {
        let _ = link::unpin(paths, &keg.name);
    }
    // brew's `remove_old_aliases`: alias links (`opt/openssl`) and versioned
    // ones (`opt/libgit2@1.9`) that pointed at the removed keg go.
    let versioned_prefix = format!("{}@", keg.name);
    for dir in [paths.opt(), paths.linked()] {
        let names = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| aliases.contains(name) || name.starts_with(&versioned_prefix));
        for name in names.collect::<Vec<_>>() {
            let link = dir.join(&name);
            let Ok(target) = std::fs::read_link(&link) else {
                continue;
            };
            // Links to a remaining keg stay; links to the removed one now dangle.
            if !dir.join(&target).exists() {
                let _ = std::fs::remove_file(&link);
            }
        }
    }
    // `rmdir_if_possible` of `opt`.
    let _ = std::fs::remove_dir(paths.opt());
    Ok(())
}

/// Installed formulae (not being removed) whose recorded runtime
/// dependencies include any of `targets`.
fn dependents(ctx: &mut Ctx, targets: &HashSet<String>) -> Result<HashMap<String, Vec<String>>> {
    let paths = ctx.config.paths.clone();
    let mut required: HashMap<String, Vec<String>> = HashMap::new();
    for name in cellar::installed_formulae(&paths) {
        if targets.contains(&name) {
            continue;
        }
        let Some(keg) = cellar::current_keg(&paths, &name) else {
            continue;
        };
        let deps: Vec<String> = match keg
            .receipt()
            .and_then(|receipt| receipt.runtime_dependency_racks())
        {
            Some(deps) => deps,
            None => {
                let index = ctx.index()?;
                match index.resolve_formula(&name) {
                    Some(id) => install::runtime_closure(index, id)?
                        .into_iter()
                        .map(|(dep, _)| index.formula_name(dep).to_owned())
                        .collect(),
                    None => Vec::new(),
                }
            }
        };
        for dep in deps {
            if targets.contains(&dep) {
                required.entry(dep).or_default().push(name.clone());
            }
        }
    }
    Ok(required)
}

pub fn uninstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let force = args.flag(&["--force", "-f"]);
    let ignore_dependencies = args.flag(&["--ignore-dependencies"]);
    let zap = args.flag(&["--zap"]);
    let cask_only = args.flag(&["--cask", "--casks"]);
    let formula_only = args.flag(&["--formula", "--formulae"]);
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula or cask argument.\nExample: fm uninstall wget"
        );
    }
    let paths = ctx.config.paths.clone();
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    for name in &names {
        let short = name.rsplit('/').next().unwrap_or(name).to_owned();
        cellar::check_package_name(&short)?;
        // `user/repo/wget` names that tap's wget, never the core keg.
        if let Some((tap, _)) = ferment_core::tap::split_full_name(name)
            && !tap.is_official()
            && ferment_core::query::installed::Rack::read(&paths, &short)
                .is_some_and(|rack| rack.tap() != Some(tap.full().as_str()))
        {
            bail!(
                "No such keg: {name} is not installed; {short} was installed from another tap. Run `fm info {short}` to see where it came from"
            );
        }
        let is_formula = !cask_only && !cellar::kegs(&paths, &short).is_empty();
        let is_cask = !formula_only && paths.caskroom.join(&short).is_dir();
        if is_formula {
            formulae.push(short);
        } else if is_cask {
            casks.push(short);
        } else {
            // Resolve aliases and renames through the index.
            let resolved = ctx.index().ok().and_then(|index| {
                index
                    .resolve_formula(name)
                    .map(|id| index.formula_name(id).to_owned())
            });
            match resolved {
                Some(canonical) if !cellar::kegs(&paths, &canonical).is_empty() && !cask_only => {
                    formulae.push(canonical)
                }
                // brew's messages: a cask name with --cask, else the keg.
                _ if cask_only => bail!(
                    "Cask '{short}' is not installed. See installed casks with `fm list --cask`"
                ),
                _ => bail!("No such keg: {}", paths.cellar.join(&short).display()),
            }
        }
    }

    let targets: HashSet<String> = formulae.iter().cloned().collect();
    if !ignore_dependencies && !targets.is_empty() {
        let required = dependents(ctx, &targets)?;
        if !required.is_empty() {
            let mut kegs: Vec<String> = Vec::new();
            let mut by: Vec<String> = Vec::new();
            let mut needed: Vec<String> = required.keys().cloned().collect();
            needed.sort();
            for name in &needed {
                if let Some(keg) = cellar::current_keg(&paths, name) {
                    kegs.push(keg.path.display().to_string());
                }
                for dependent in &required[name] {
                    if !by.contains(dependent) {
                        by.push(dependent.clone());
                    }
                }
            }
            by.sort();
            let it = if kegs.len() == 1 { "it is" } else { "they are" };
            let which = if by.len() == 1 { "is" } else { "are" };
            bail!(
                "Refusing to uninstall {}\nbecause {it} required by {}, which {which} currently installed.\nYou can override this and force removal with:\n  fm uninstall --ignore-dependencies {}",
                sentence(&kegs),
                sentence(&by),
                needed.join(" ")
            );
        }
    }

    let mut code = 0;
    for name in &formulae {
        if !force && cellar::pinned_version(&paths, name).is_some() {
            ui::error(&format!(
                "{name} is pinned. You must unpin it to uninstall."
            ));
            code = 1;
            continue;
        }
        let kegs = cellar::kegs(&paths, name);
        let selected: Vec<Keg> = if force {
            kegs.clone()
        } else {
            match cellar::current_keg(&paths, name) {
                Some(keg) => vec![keg],
                None => continue,
            }
        };
        for keg in &selected {
            if dry_run {
                ui::say(format_args!(
                    "Would uninstall {} ({})",
                    keg.path.display(),
                    cellar::abv(&keg.path)
                ));
                continue;
            }
            remove_keg(&paths, keg, ctx.quiet)?;
        }
        if !dry_run {
            let remaining = cellar::kegs(&paths, name);
            if let Some(left) = remaining.last() {
                ui::say(format_args!(
                    "{name} {} is still installed.\nTo remove all versions, run:\n  fm uninstall --force {name}",
                    remaining
                        .iter()
                        .map(|keg| keg.version.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                let _ = link::optlink(&paths, left, &[]);
            }
        }
    }
    if !casks.is_empty() {
        code |= super::cask::uninstall(ctx, &casks, force, zap, dry_run)?;
    }
    Ok(code)
}

pub fn autoremove(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let dry_run = args.flag(&["--dry-run", "-n"]);
    args.named()?;
    let config = ctx.config.clone();
    let mut removable: Vec<String> = Vec::new();
    // Removing one dependency can make its own dependencies unneeded.
    loop {
        let index = ctx.index()?;
        let found: Vec<String> = install::unneeded_dependencies(&config, index)
            .into_iter()
            .filter(|name| !removable.contains(name))
            .collect();
        if found.is_empty() || dry_run {
            removable.extend(found);
            break;
        }
        for name in &found {
            for keg in cellar::kegs(&config.paths, name) {
                remove_keg(&config.paths, &keg, true)?;
            }
        }
        removable.extend(found);
    }
    if removable.is_empty() {
        return Ok(0);
    }
    removable.sort();
    let noun = if removable.len() == 1 {
        "formula"
    } else {
        "formulae"
    };
    if dry_run {
        ui::ohai(&format!(
            "Would autoremove {} unneeded {noun}:",
            removable.len()
        ));
    } else {
        ui::ohai(&format!(
            "Autoremoving {} unneeded {noun}:",
            removable.len()
        ));
    }
    for name in removable {
        ui::say(format_args!("{name}"));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::sentence;

    #[test]
    fn sentences() {
        assert_eq!(
            sentence(&["a".into(), "b".into(), "c".into()]),
            "a, b and c"
        );
        assert_eq!(sentence(&["curl".into(), "wget".into()]), "curl and wget");
    }
}
