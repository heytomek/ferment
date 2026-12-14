//! Developer commands that read formula and cask sources: `cat`, `formula`
//! and `options`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::query::names::{self, Only, Package};
use std::io::Write as _;
use std::path::PathBuf;

/// The Ruby file of `name`: a tap's file for `user/repo/name`, else the
/// homebrew/core or homebrew/cask source (`ferment_core::source`).
fn source_path(ctx: &mut Ctx, name: &str, only: Only) -> Result<PathBuf> {
    let config = ctx.config.clone();
    if let Some((tap, item)) =
        ferment_core::tap::split_full_name(name).filter(|(tap, _)| !tap.is_official())
    {
        let formula = (only != Only::Cask)
            .then(|| ferment_core::tap::find_formula_file(&config.paths, &tap, &item))
            .flatten();
        let cask = (only != Only::Formula)
            .then(|| ferment_core::tap::find_cask_file(&config.paths, &tap, &item))
            .flatten();
        return formula.or(cask).ok_or_else(|| {
            anyhow!(
                "{name}'s source doesn't exist on disk. Check the name, or tap {} with `fm tap {}`",
                tap.full(),
                tap.full()
            )
        });
    }
    let index = ctx.index()?;
    match names::resolve(index, &config.paths, name, only).map_err(anyhow::Error::msg)? {
        Package::Formula(id) => ferment_core::source::core_formula(&config, index, id),
        Package::Cask(id) => ferment_core::source::core_cask(&config, index, id),
        Package::Installed { full_name, .. } => {
            let (tap, item) = ferment_core::tap::split_full_name(&full_name)
                .ok_or_else(|| anyhow!("{full_name} is not a tap formula name"))?;
            ferment_core::tap::find_formula_file(&config.paths, &tap, &item).ok_or_else(|| {
                anyhow!(
                    "{full_name}'s source doesn't exist on disk. Tap {} again with `fm tap {}`",
                    tap.full(),
                    tap.full()
                )
            })
        }
    }
}

fn only(args: &mut Args) -> Result<Only> {
    Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)
}

/// `cat [--formula|--cask] name...`: print the Ruby source.
pub fn cat(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = only(args)?;
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula or cask argument.\nExample: fm cat wget"
        );
    }
    let mut out = std::io::stdout().lock();
    for name in &named {
        let path = source_path(ctx, name, only)?;
        out.write_all(&std::fs::read(&path)?)?;
    }
    Ok(0)
}

/// `formula name...`: print the path of each formula's Ruby file.
pub fn formula(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula argument.\nExample: fm formula wget"
        );
    }
    for name in &named {
        println!("{}", source_path(ctx, name, Only::Formula)?.display());
    }
    Ok(0)
}

/// `options [--compact] [--installed] [formula...]`: brew's option listing.
pub fn options(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let compact = args.flag(&["--compact"]);
    let installed = args.flag(&["--installed"]);
    let mut named = args.named()?;
    let config = ctx.config.clone();
    if named.is_empty() {
        named = if installed {
            ferment_core::query::installed::racks(&config.paths)
                .iter()
                .map(|rack| rack.full_name())
                .collect()
        } else {
            // Core formulae have no options; tap formulae may.
            ferment_core::tap::installed_taps(&config.paths)
                .iter()
                .filter(|tap| !tap.is_official())
                .flat_map(|tap| {
                    ferment_core::tap::formula_names(&config.paths, tap)
                        .into_iter()
                        .map(move |name| format!("{}/{name}", tap.full()))
                })
                .collect()
        };
        named.sort();
    }
    let many = named.len() > 1;
    for name in &named {
        let (full_name, mut options, head) = if ferment_core::tap::split_full_name(name)
            .is_some_and(|(tap, _)| !tap.is_official())
        {
            let formula = ferment_core::tap::load_formula(&config, name, true)?;
            let options: Vec<(String, String)> = formula
                .record
                .get("options")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .map(|option| {
                    let text = |key: &str| {
                        option
                            .get(key)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned()
                    };
                    (text("option"), text("description"))
                })
                .collect();
            let head = formula.record.get("head_url_args").is_some();
            (name.clone(), options, head)
        } else {
            let index = ctx.index()?;
            let id = index.resolve_formula(name).ok_or_else(|| {
                anyhow!("No available formula with the name \"{name}\".\nSearch for it with `fm search {name}`")
            })?;
            let record = index.formula_record(id)?;
            (
                index.formula_name(id).to_owned(),
                Vec::new(),
                !record.head_url_args.is_empty(),
            )
        };
        if options.is_empty() {
            continue;
        }
        options.sort();
        if compact {
            let flags: Vec<&str> = options.iter().map(|(flag, _)| flag.as_str()).collect();
            println!("{}", flags.join(" "));
            continue;
        }
        if many {
            println!("{full_name}");
        }
        for (flag, description) in &options {
            println!("{flag}\n\t{description}");
        }
        if head {
            println!("--HEAD\n\tInstall HEAD version");
        }
        println!();
    }
    Ok(0)
}
