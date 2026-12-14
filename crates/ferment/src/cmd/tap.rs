//! `tap`, `untap`, `tap-info`, `trust` and `untrust`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::tap::{self, TapName};
use ferment_core::trust;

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
                ferment_core::ui::say(format_args!("{}", tap.full()));
            }
            Ok(0)
        }
        [name] => {
            tap::tap_with(paths, &parse(name)?, None, ctx.quiet, force)?;
            Ok(0)
        }
        [name, url] => {
            tap::tap_with(paths, &parse(name)?, Some(url), ctx.quiet, force)?;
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
    // The bare flag first: `value` would take the next name as its version.
    let json = args.flag(&["--json"]) || args.value("--json").is_some();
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
        ferment_core::ui::say(format_args!("{}", serde_json::to_string_pretty(&list)?));
        return Ok(0);
    }
    if named.is_empty() && !installed {
        ferment_core::ui::say(format_args!("{} taps", taps.len()));
        return Ok(0);
    }
    for tap in taps {
        let path = tap.path(paths);
        ferment_core::ui::say(format_args!(
            "{}: {}",
            tap.full(),
            if path.is_dir() {
                "Installed"
            } else {
                "Not installed"
            }
        ));
        if path.is_dir() {
            ferment_core::ui::say(format_args!("{}\nFrom: {}", path.display(), tap.remote()));
        }
    }
    Ok(0)
}

/// The kind a `trust`/`untrust` flag selects.
fn selected_kind(args: &mut Args) -> Result<Option<trust::Kind>> {
    let flags = [
        (args.flag(&["--tap", "--taps"]), trust::Kind::Tap),
        (
            args.flag(&["--formula", "--formulae"]),
            trust::Kind::Formula,
        ),
        (args.flag(&["--cask", "--casks"]), trust::Kind::Cask),
        (
            args.flag(&["--command", "--commands"]),
            trust::Kind::Command,
        ),
    ];
    let chosen: Vec<trust::Kind> = flags
        .into_iter()
        .filter_map(|(set, kind)| set.then_some(kind))
        .collect();
    match chosen.as_slice() {
        [] => Ok(None),
        [kind] => Ok(Some(*kind)),
        _ => bail!(
            "Invalid usage: Options --tap, --formula, --cask and --command are mutually exclusive. Pass one of them"
        ),
    }
}

/// The trust store entry `name` stands for, like brew's `Trust.target`:
/// `user/repo` is a tap; `user/repo/name` is the formula, cask or command
/// of that name in the tap (ambiguous names need a flag).
fn trust_target(
    paths: &ferment_core::config::Paths,
    name: &str,
    kind: Option<trust::Kind>,
) -> Result<(trust::Kind, Option<TapName>, String)> {
    if kind.is_none_or(|kind| kind == trust::Kind::Tap) && name.matches('/').count() == 1 {
        let tap = parse(name)?;
        let reference = trust::tap_reference(paths, &tap);
        return Ok((trust::Kind::Tap, Some(tap), reference));
    }
    let (tap, item) = tap::split_full_name(name).ok_or_else(|| {
        anyhow!("Invalid usage: Trust targets must be fully-qualified tap, formula, cask or command names. Use user/repo or user/repo/name")
    })?;
    let kind = match kind {
        Some(kind) => kind,
        None => {
            let formula = tap::find_formula_file(paths, &tap, &item).is_some();
            let cask = tap::find_cask_file(paths, &tap, &item).is_some();
            match (formula, cask) {
                (true, false) => trust::Kind::Formula,
                (false, true) => trust::Kind::Cask,
                (true, true) => bail!(
                    "Invalid usage: Ambiguous trust target {name}. Use `--formula`, `--cask` or `--command`"
                ),
                (false, false) => bail!(
                    "Invalid usage: No formula, cask or command found for {name}. Tap {} first, or pass `--formula`, `--cask` or `--command`",
                    tap.full()
                ),
            }
        }
    };
    let entry = trust::item_entry(paths, &tap, &item);
    Ok((kind, Some(tap), entry))
}

/// `trust [--json=v1] [--tap|--formula|--cask|--command] [name ...]`.
pub fn trust(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let kind = selected_kind(args)?;
    let json = if args.flag(&["--json"]) {
        Some("v1".to_owned())
    } else {
        args.value("--json")
    };
    let named = args.named()?;
    let kinds: Vec<trust::Kind> = kind.map_or_else(|| trust::Kind::ALL.to_vec(), |kind| vec![kind]);
    if let Some(version) = json {
        if version != "v1" {
            bail!("Invalid usage: invalid JSON version: {version}. Use `--json=v1`");
        }
        if !named.is_empty() {
            bail!("Invalid usage: `--json=v1` requires no named arguments");
        }
        let document = match kind {
            Some(kind) => serde_json::Value::from(trust::entries(kind)),
            None => serde_json::Value::Object(
                kinds
                    .iter()
                    .map(|kind| (kind.plural().to_owned(), trust::entries(*kind).into()))
                    .collect(),
            ),
        };
        ferment_core::ui::say(format_args!("{}", serde_json::to_string_pretty(&document)?));
        return Ok(0);
    }
    if named.is_empty() {
        ferment_core::ui::say(format_args!("All official taps and commands are trusted."));
        let mut printed = false;
        for kind in &kinds {
            let values = trust::entries(*kind);
            if values.is_empty() {
                continue;
            }
            ferment_core::ui::say(format_args!("Trusted {}:", kind.plural()));
            for value in values {
                ferment_core::ui::say(format_args!("  {value}"));
            }
            printed = true;
        }
        if !printed {
            ferment_core::ui::say(format_args!(
                "No trusted taps, formulae, casks or commands."
            ));
        }
        return Ok(0);
    }
    let paths = &ctx.config.paths;
    for name in named {
        let (kind, tap, entry) = trust_target(paths, &name, kind)?;
        if kind == trust::Kind::Tap && tap.as_ref().is_some_and(TapName::is_official) {
            ferment_core::ui::say(format_args!("Official tap {entry} is always trusted."));
            continue;
        }
        let action = if trust::update(kind, &entry, true)? {
            "Trusted"
        } else {
            "Already trusted"
        };
        ferment_core::ui::say(format_args!("{action} {}: {entry}", kind.name()));
    }
    Ok(0)
}

/// `untrust [--tap|--formula|--cask|--command] [name ...]`.
pub fn untrust(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let kind = selected_kind(args)?;
    let named = args.named()?;
    let paths = &ctx.config.paths;
    if named.is_empty() {
        let kinds: Vec<trust::Kind> =
            kind.map_or_else(|| trust::Kind::ALL.to_vec(), |kind| vec![kind]);
        let untrusted: Vec<TapName> = tap::installed_taps(paths)
            .into_iter()
            .filter(|tap| !tap.is_official() && !trust::tap_trusted(paths, tap))
            .collect();
        let mut printed = false;
        for kind in kinds {
            let mut values: Vec<String> = Vec::new();
            for tap in &untrusted {
                if kind == trust::Kind::Tap {
                    values.push(tap.full());
                    continue;
                }
                let names = match kind {
                    trust::Kind::Formula => tap::formula_names(paths, tap),
                    trust::Kind::Cask => tap::cask_names(paths, tap),
                    _ => tap::command_names(paths, tap),
                };
                values.extend(
                    names
                        .into_iter()
                        .filter(|name| !trust::item_trusted(paths, kind, tap, name))
                        .map(|name| format!("{}/{name}", tap.full())),
                );
            }
            values.sort();
            if values.is_empty() {
                continue;
            }
            ferment_core::ui::say(format_args!("Untrusted {}:", kind.plural()));
            for value in values {
                ferment_core::ui::say(format_args!("  {value}"));
            }
            printed = true;
        }
        if !printed {
            ferment_core::ui::say(format_args!(
                "No untrusted taps, formulae, casks or commands."
            ));
        }
        return Ok(0);
    }
    for name in named {
        let (kind, tap, entry) = trust_target(paths, &name, kind)?;
        if kind == trust::Kind::Tap && tap.as_ref().is_some_and(TapName::is_official) {
            ferment_core::ui::say(format_args!("Official tap {entry} is always trusted."));
            continue;
        }
        let mut removed = trust::update(kind, &entry, false)?;
        if kind == trust::Kind::Tap {
            for item_kind in [
                trust::Kind::Formula,
                trust::Kind::Cask,
                trust::Kind::Command,
            ] {
                for item in trust::entries(item_kind) {
                    if item.starts_with(&format!("{entry}/")) {
                        removed |= trust::update(item_kind, &item, false)?;
                    }
                }
            }
        }
        let action = if removed { "Untrusted" } else { "Not trusted" };
        ferment_core::ui::say(format_args!("{action} {}: {entry}", kind.name()));
    }
    Ok(0)
}
