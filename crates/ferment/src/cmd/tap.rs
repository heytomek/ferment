//! `tap`, `untap` and `tap-info`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::tap::{self, TapName};

fn parse(name: &str) -> Result<TapName> {
    TapName::parse(name).ok_or_else(|| {
        anyhow!("Invalid tap name: '{name}'. Use user/repo, for example racetozero/tap")
    })
}

pub fn tap(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let force = args.flag(&["--force", "-f"]);
    args.flag(&[
        "--custom-remote",
        "--repair",
        "--shallow",
        "--force-auto-update",
        "--eval-all",
    ]);
    let named = args.named()?;
    let paths = &ctx.config.paths;
    match named.as_slice() {
        [] => {
            for tap in tap::installed_taps(paths) {
                println!("{}", tap.full());
            }
            Ok(0)
        }
        [name] => {
            let _ = force;
            tap::tap(paths, &parse(name)?, None, ctx.quiet)?;
            Ok(0)
        }
        [name, url] => {
            tap::tap(paths, &parse(name)?, Some(url), ctx.quiet)?;
            Ok(0)
        }
        _ => bail!(
            "Invalid usage: fm tap takes a tap name and an optional URL.\nExample: fm tap racetozero/tap"
        ),
    }
}

pub fn untap(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let force = args.flag(&["--force", "-f"]);
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 tap argument.\nExample: fm untap racetozero/tap"
        );
    }
    for name in named {
        tap::untap(&ctx.config.paths, &parse(&name)?, force)?;
    }
    Ok(0)
}

pub fn tap_info(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let installed = args.flag(&["--installed"]);
    let json = args.value("--json").is_some() || args.flag(&["--json"]);
    let named = args.named()?;
    let paths = &ctx.config.paths;
    let taps: Vec<TapName> = if installed || named.is_empty() {
        tap::installed_taps(paths)
    } else {
        named
            .iter()
            .map(|name| parse(name))
            .collect::<Result<_>>()?
    };
    if json {
        let list: Vec<serde_json::Value> = taps
            .iter()
            .map(|tap| {
                let path = tap.path(paths);
                serde_json::json!({
                    "name": tap.full(),
                    "user": tap.user,
                    "repo": tap.repo,
                    "path": path.to_string_lossy(),
                    "installed": path.is_dir(),
                    "official": tap.is_official(),
                    "remote": tap.remote(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(0);
    }
    if named.is_empty() && !installed {
        println!("{} taps", taps.len());
        return Ok(0);
    }
    for tap in taps {
        let path = tap.path(paths);
        println!(
            "{}: {}",
            tap.full(),
            if path.is_dir() {
                "Installed"
            } else {
                "Not installed"
            }
        );
        if path.is_dir() {
            println!("{}\nFrom: {}", path.display(), tap.remote());
        }
    }
    Ok(0)
}
