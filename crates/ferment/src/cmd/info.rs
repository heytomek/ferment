//! `info`/`abv`, `desc` and `home`.

use super::Ctx;
use super::search::{self, Field, Query};
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::query::installed::{self, Rack};
use ferment_core::query::json;
use ferment_core::query::names::{self, Only, Package};
use std::io::Write as _;

mod human {
    use super::*;

    pub fn print(ctx: &mut Ctx, named: &[String], installed_flag: bool, only: Only) -> Result<u8> {
        let _ = (ctx, named, installed_flag, only);
        bail!("not implemented yet")
    }
}

pub fn info(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let bare_json = args.flag(&["--json"]);
    let json = args.value("--json").or_else(|| bare_json.then(|| "v1".to_owned()));
    let installed_flag = args.flag(&["--installed"]);
    let only = Only::from_flags(args.flag(&["--formula", "--formulae"]), args.flag(&["--cask", "--casks"]))
        .map_err(anyhow::Error::msg)?;
    args.flag(&["--eval-all"]);
    for unsupported in ["--analytics", "--github", "--github-packages-downloads", "--fetch-manifest", "--variations", "--sizes"] {
        if args.flag(&[unsupported]) {
            bail!("`fm info {unsupported}` is not supported yet. Run `brew info {unsupported}` for that view");
        }
    }
    for unsupported in ["--days", "--category"] {
        if args.value(unsupported).is_some() {
            bail!("`fm info {unsupported}` needs `--analytics`, which ferment does not support. Run `brew info --analytics {unsupported}=VALUE`");
        }
    }
    let named = args.named()?;
    match json.as_deref() {
        Some(version) => print_json(ctx, version, &named, installed_flag, only),
        None => human::print(ctx, &named, installed_flag, only),
    }
}

/// `info --json[=v1|v2]`.
fn print_json(ctx: &mut Ctx, version: &str, named: &[String], installed_flag: bool, only: Only) -> Result<u8> {
    if version != "v1" && version != "v2" {
        bail!("Invalid usage: invalid JSON version: {version}. Use `--json=v2` (or `--json=v1` for formulae only)");
    }
    if version == "v1" && only == Only::Cask {
        bail!("Invalid usage: Cannot specify `--cask` when using `--json=v1`! Use `--json=v2` for casks");
    }
    let config = ctx.config.clone();
    let paths = config.paths.clone();
    let index = ctx.index()?;
    let mut formulae: Vec<serde_json::Value> = Vec::new();
    let mut casks: Vec<serde_json::Value> = Vec::new();
    if named.is_empty() && !installed_flag {
        if only.formulae() {
            for id in 0..index.formula_count() {
                formulae.push(json::formula(&config, index, id)?);
            }
        }
        if only.casks() && version == "v2" {
            for id in 0..index.cask_count() {
                casks.push(json::cask(&config, index, id)?);
            }
        }
    } else if installed_flag && named.is_empty() {
        if only.formulae() {
            for rack in installed::racks(&paths) {
                match (rack.tap(), index.formula_id(&rack.name)) {
                    (None, Some(id)) => formulae.push(json::formula(&config, index, id)?),
                    _ => formulae.push(json::installed_tap_formula(&rack)),
                }
            }
        }
        if only.casks() && version == "v2" {
            for cask in installed::casks(&paths) {
                if let Some(id) = index.cask_id(&cask.token) {
                    casks.push(json::cask(&config, index, id)?);
                }
            }
        }
    } else {
        let only = if version == "v1" { Only::Formula } else { only };
        for name in named {
            match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => formulae.push(json::formula(&config, index, id)?),
                Package::Cask(id) => casks.push(json::cask(&config, index, id)?),
                Package::Installed { name, .. } => {
                    if let Some(rack) = Rack::read(&paths, &name) {
                        formulae.push(json::installed_tap_formula(&rack));
                    }
                }
            }
        }
    }
    let document = if version == "v1" {
        serde_json::Value::Array(formulae)
    } else {
        serde_json::json!({ "formulae": formulae, "casks": casks })
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &document)?;
    writeln!(out)?;
    out.flush()?;
    Ok(0)
}

pub fn desc(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let search_flag = args.flag(&["--search", "-s"]);
    let name_flag = args.flag(&["--name", "-n"]);
    let description_flag = args.flag(&["--description"]);
    // `-d` is also brew's global `--debug`; inside `desc` it means `--description`.
    let short_d = std::env::args().skip(1).any(|arg| arg == "-d");
    let description_flag = description_flag || short_d;
    args.flag(&["--eval-all"]);
    let only = Only::from_flags(args.flag(&["--formula", "--formulae"]), args.flag(&["--cask", "--casks"]))
        .map_err(anyhow::Error::msg)?;
    let named = args.named()?;
    if named.is_empty() {
        bail!("Invalid usage: This command requires at least 1 formula or cask argument. Run `fm desc NAME` or `fm desc --search TEXT`");
    }
    if [search_flag, name_flag, description_flag].iter().filter(|on| **on).count() > 1 {
        bail!("Options --search, --name and --description are mutually exclusive. Pass only one of them");
    }
    let field = if search_flag {
        Some(Field::Either)
    } else if name_flag {
        Some(Field::Name)
    } else if description_flag {
        Some(Field::Description)
    } else {
        None
    };
    if let Some(field) = field {
        let query = Query::parse(&named.join(" "))?;
        search::search_descriptions(ctx, &query, field, only, false)?;
        return Ok(0);
    }
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let mut lines: Vec<(String, String)> = Vec::new();
    for name in &named {
        match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
            Package::Formula(id) => {
                let desc = index.formula_desc(id);
                lines.push((index.formula_name(id).to_owned(), desc.to_owned()));
            }
            Package::Cask(id) => {
                let record = index.cask_record(id)?;
                let Some(desc) = record.desc.filter(|desc| !desc.is_empty()) else { continue };
                let names = record.names.join(", ");
                let text = if names.is_empty() { desc } else { format!("({names}) {desc}") };
                lines.push((index.cask_token(id).to_owned(), text));
            }
            Package::Installed { full_name, .. } => bail!(
                "{full_name} is a third-party tap formula and ferment cannot read tap formula files yet. Run `brew desc {full_name}` instead"
            ),
        }
    }
    lines.sort();
    lines.dedup();
    let mut out = std::io::stdout().lock();
    for (name, desc) in lines {
        writeln!(out, "{name}: {desc}")?;
    }
    Ok(0)
}

pub fn home(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = Only::from_flags(args.flag(&["--formula", "--formulae"]), args.flag(&["--cask", "--casks"]))
        .map_err(anyhow::Error::msg)?;
    let named = args.named()?;
    let mut targets: Vec<(String, String)> = Vec::new();
    if named.is_empty() {
        targets.push(("Homebrew".to_owned(), "https://brew.sh".to_owned()));
    } else {
        let paths = ctx.config.paths.clone();
        let index = ctx.index()?;
        for name in &named {
            match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => {
                    let record = index.formula_record(id)?;
                    let homepage = record.homepage.unwrap_or_default();
                    targets.push((index.formula_name(id).to_owned(), homepage));
                }
                Package::Cask(id) => {
                    let record = index.cask_record(id)?;
                    targets.push((index.cask_token(id).to_owned(), record.homepage.unwrap_or_default()));
                }
                Package::Installed { full_name, .. } => bail!(
                    "{full_name} is a third-party tap formula and ferment cannot read tap formula files yet. Run `brew home {full_name}` instead"
                ),
            }
        }
    }
    let browser = std::env::var("HOMEBREW_BROWSER").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| {
        if cfg!(target_os = "macos") { "open".to_owned() } else { "xdg-open".to_owned() }
    });
    let mut out = std::io::stdout().lock();
    for (name, homepage) in &targets {
        if named.is_empty() {
            writeln!(out, "Opening {name} homepage")?;
        } else {
            writeln!(out, "Opening homepage for {name}")?;
        }
        out.flush()?;
        let status = std::process::Command::new(&browser)
            .arg(homepage)
            .status()
            .with_context(|| format!("run `{browser} {homepage}`. Set HOMEBREW_BROWSER to a program that opens URLs"))?;
        if !status.success() {
            bail!("`{browser} {homepage}` failed with {status}. Set HOMEBREW_BROWSER to a program that opens URLs");
        }
    }
    Ok(0)
}
