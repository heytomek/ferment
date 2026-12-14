//! `link`, `unlink`, `pin` and `unpin`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::cellar::{self, Keg};
use ferment_core::link::{self, LinkOptions};
use ferment_core::ui;

/// The keg a formula name refers to, resolving aliases through the index.
fn keg_for(ctx: &mut Ctx, name: &str) -> Result<Keg> {
    let paths = ctx.config.paths.clone();
    if let Some(keg) = cellar::current_keg(&paths, name) {
        return Ok(keg);
    }
    let canonical = ctx.index().ok().and_then(|index| {
        index
            .resolve_formula(name)
            .map(|id| index.formula_name(id).to_owned())
    });
    canonical
        .and_then(|canonical| cellar::current_keg(&paths, &canonical))
        .ok_or_else(|| anyhow!("No such keg: {}", paths.cellar.join(name).display()))
}

pub fn link(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let overwrite = args.flag(&["--overwrite"]);
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let force = args.flag(&["--force", "-f"]);
    args.flag(&["--HEAD"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm link wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::linked_version(&paths, &keg.name).as_deref() == Some(keg.version.as_str())
            && !dry_run
        {
            ui::warn(&format!(
                "Already linked: {}\nTo relink, run:\n  fm unlink {} && fm link {}",
                keg.path.display(),
                keg.name,
                keg.name
            ));
            continue;
        }
        let record = ctx.index().ok().and_then(|index| {
            index
                .resolve_formula(&keg.name)
                .and_then(|id| index.formula_record(id).ok())
        });
        let keg_only = record
            .as_ref()
            .is_some_and(|record| record.is_keg_only_on(&ctx.config.platform));
        if keg_only && !force {
            ui::warn(&format!(
                "{} is keg-only and must be linked with `--force`.",
                keg.name
            ));
            continue;
        }
        if dry_run {
            let report = link::link(
                &paths,
                &keg,
                LinkOptions {
                    overwrite,
                    dry_run: true,
                },
            )?;
            if overwrite {
                ui::say(format_args!("Would remove:"));
            } else {
                ui::say(format_args!("Would link:"));
            }
            for line in report.listed {
                ui::say(format_args!("{line}"));
            }
            continue;
        }
        link::optlink(&paths, &keg, &[])?;
        let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
        ui::put(format_args!("Linking {}... ", shown.display()));
        let report = link::link(
            &paths,
            &keg,
            LinkOptions {
                overwrite,
                dry_run: false,
            },
        )?;
        ui::say(format_args!("{} symlinks created.", report.created));
    }
    Ok(0)
}

pub fn unlink(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm unlink wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let kegs = {
            let keg = keg_for(ctx, &name)?;
            cellar::kegs(&paths, &keg.name)
        };
        for keg in kegs {
            if dry_run {
                ui::say(format_args!("Would remove:"));
                link::unlink(&paths, &keg, true)?;
                continue;
            }
            let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
            let removed = link::unlink(&paths, &keg, false)?;
            if removed > 0 || cellar::linked_version(&paths, &keg.name).is_none() {
                ui::say(format_args!(
                    "Unlinking {}... {removed} symlinks removed.",
                    shown.display()
                ));
            }
        }
    }
    Ok(0)
}

pub fn pin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.flag(&["--formula", "--formulae"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm pin wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::pinned_version(&paths, &keg.name).is_some() {
            ui::warn(&format!("{} already pinned", keg.name));
            continue;
        }
        // brew pins the newest installed keg.
        let newest = cellar::kegs(&paths, &keg.name).pop().unwrap_or(keg);
        link::pin(&paths, &newest)?;
    }
    Ok(0)
}

pub fn unpin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.flag(&["--formula", "--formulae"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm unpin wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::pinned_version(&paths, &keg.name).is_none() {
            ui::warn(&format!("{} not pinned", keg.name));
            continue;
        }
        link::unpin(&paths, &keg.name)?;
    }
    Ok(0)
}
