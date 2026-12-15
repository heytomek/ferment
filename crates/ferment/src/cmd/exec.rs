//! `exec` (`x`): brew's "run a command from formulae, installing them if
//! needed", and `run`, zerobrew's form of the same.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, anyhow, bail};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;

/// The keg `opt/<name>` points to, else the only keg in the rack.
fn latest_keg(paths: &ferment_core::config::Paths, formula: &str) -> Option<PathBuf> {
    let name = formula.rsplit('/').next().unwrap_or(formula);
    let opt = paths.opt().join(name);
    if opt.is_dir() {
        return std::fs::canonicalize(&opt).ok();
    }
    let kegs: Vec<PathBuf> = std::fs::read_dir(paths.cellar.join(name))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    match kegs.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// Install `formula` with fm itself, keeping our stdout for the command.
fn install(formula: &str) -> Result<()> {
    let ourselves = std::env::current_exe().context("find the fm executable")?;
    let status = std::process::Command::new(ourselves)
        .args(["install", "--formula", formula])
        .stdout(std::io::stderr())
        .status()
        .with_context(|| format!("run fm install {formula}"))?;
    if !status.success() {
        bail!("installing {formula} failed ({status})");
    }
    Ok(())
}

/// Run `executable` (a name found in `formulae`, or a path when `formulae`
/// were given) with the formulae and their dependencies first on `PATH`.
fn run_with(
    ctx: &mut Ctx,
    formulae: Vec<String>,
    executable: &str,
    rest: &[String],
    provider_lookup: bool,
) -> Result<u8> {
    let paths = ctx.config.paths.clone();
    for formula in &formulae {
        if latest_keg(&paths, formula).is_none() {
            if provider_lookup {
                ferment_core::ui::ohai_stderr(&format!(
                    "Installing `{formula}` because it provides `{executable}`."
                ));
            } else {
                ferment_core::ui::ohai_stderr(&format!("Installing `{formula}`."));
            }
            install(formula)?;
        }
    }
    let mut program = PathBuf::from(executable);
    if provider_lookup {
        let found = formulae.iter().find_map(|formula| {
            let name = formula.rsplit('/').next().unwrap_or(formula);
            let opt = paths.opt().join(name);
            let keg = latest_keg(&paths, formula);
            [opt.join("bin"), opt.join("sbin")]
                .into_iter()
                .chain(
                    keg.iter()
                        .flat_map(|keg| [keg.join("bin"), keg.join("sbin")]),
                )
                .map(|dir| dir.join(executable))
                .find(|candidate| candidate.is_file())
        });
        program = found.ok_or_else(|| {
            anyhow!(
                "`{executable}` was not found in formulae: {}.",
                formulae.join(" ")
            )
        })?;
    }
    // The formulae, then their runtime dependencies, ahead of PATH.
    let mut entries: Vec<PathBuf> = Vec::new();
    let add = |formula: &str, entries: &mut Vec<PathBuf>| {
        let name = formula.rsplit('/').next().unwrap_or(formula);
        let opt = paths.opt().join(name);
        let keg = latest_keg(&paths, formula);
        for dir in [opt.join("bin"), opt.join("sbin")].into_iter().chain(
            keg.iter()
                .flat_map(|keg| [keg.join("bin"), keg.join("sbin")]),
        ) {
            if dir.is_dir() && !entries.contains(&dir) {
                entries.push(dir);
            }
        }
    };
    for formula in &formulae {
        add(formula, &mut entries);
    }
    for formula in &formulae {
        let deps: Vec<String> = match ctx.index()?.resolve_formula(formula) {
            Some(id) => {
                let index = ctx.index()?;
                ferment_core::install::runtime_closure(index, id)?
                    .into_iter()
                    .map(|(dep, _)| index.formula_name(dep).to_owned())
                    .collect()
            }
            None => Vec::new(),
        };
        for dep in deps {
            add(&dep, &mut entries);
        }
    }
    let base = std::env::var_os("HOMEBREW_PATH")
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let path = std::env::join_paths(entries.iter().cloned().chain(std::env::split_paths(&base)))
        .context("build PATH")?;
    let mut command = std::process::Command::new(&program);
    command.args(rest).env("PATH", path);
    // Agent mode wraps the program's output in the envelope, so fm must
    // outlive it instead of becoming it.
    if ferment_core::ui::mode() == ferment_core::ui::Mode::Agent {
        let status = command
            .status()
            .with_context(|| format!("run {}. Check that it is installed", program.display()))?;
        return Ok(status.code().map_or(1, |code| code.clamp(0, 255) as u8));
    }
    let error = command.exec();
    Err(anyhow!("could not run {} ({error})", program.display()))
}

/// `exec [--formulae=a,b] [--] command [args...]`.
pub fn exec(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    if args.value("--sandbox").is_some() || args.flag(&["--deny-network"]) {
        bail!(
            "`fm exec --sandbox` is not implemented in this version of ferment yet. Run `fm exec` without --sandbox, or update with `fm self-update`"
        );
    }
    let formulae_arg = args.value("--formulae");
    let named = args.named()?;
    let Some((executable, rest)) = named.split_first() else {
        bail!(
            "Invalid usage: This command requires a command argument.\nExample: fm exec --formulae=jq,yq -- ./script.sh"
        );
    };
    if let Some(list) = formulae_arg {
        let formulae: Vec<String> = list.split(',').map(|f| f.trim().to_owned()).collect();
        if formulae.iter().any(String::is_empty) {
            bail!("`--formulae` entries must not be empty. Example: --formulae=jq,yq");
        }
        return run_with(ctx, formulae, executable, rest, false);
    }
    if executable.contains('/') {
        bail!("Executable name must not contain path separators without `--formulae`.");
    }
    let text = super::misc::executables_database(ctx)?;
    let matching: Vec<String> = super::misc::providers(&text, executable)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let first = matching
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("No Homebrew formula found for `{executable}`."))?;
    let paths = ctx.config.paths.clone();
    let selected = matching
        .iter()
        .find(|formula| latest_keg(&paths, formula).is_some())
        .cloned()
        .unwrap_or(first);
    run_with(ctx, vec![selected], executable, rest, true)
}

/// `run formula [args...]` (zerobrew's command): install the formula if
/// needed and run its executable of the same name.
pub fn run(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let Some((formula, rest)) = named.split_first() else {
        bail!(
            "Invalid usage: This command requires a formula argument.\nExample: fm run jq --version"
        );
    };
    let name = formula.rsplit('/').next().unwrap_or(formula).to_owned();
    run_with(ctx, vec![formula.clone()], &name, rest, true)
}
