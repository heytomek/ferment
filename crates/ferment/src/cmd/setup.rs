//! Set-up and housekeeping commands that zerobrew ships: `init`, `gc`,
//! `reset` and `install-alias`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::ui;
use std::path::{Path, PathBuf};

/// The directories a Homebrew prefix has.
const PREFIX_DIRS: &[&str] = &[
    "bin",
    "etc",
    "include",
    "lib",
    "opt",
    "sbin",
    "share",
    "var/homebrew/linked",
    "Cellar",
    "Caskroom",
    "Frameworks",
];

/// fm's path that survives upgrades: `<prefix>/bin/<name>` when this
/// executable is inside a Cellar keg (fm installed from its tap), else itself.
fn stable_exe(ctx: &Ctx) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("find the fm executable")?;
    let cellar = std::fs::canonicalize(&ctx.config.paths.cellar)
        .unwrap_or_else(|_| ctx.config.paths.cellar.clone());
    if exe.starts_with(&cellar) || exe.starts_with(&ctx.config.paths.cellar) {
        let linked = ctx
            .config
            .paths
            .prefix
            .join("bin")
            .join(exe.file_name().unwrap_or_default());
        if linked.exists() {
            return Ok(linked);
        }
    }
    Ok(exe)
}

/// `init [--no-modify-path]`: create the prefix's directories and add
/// `eval "$(fm shellenv)"` to the login shell's profile.
pub fn init(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let no_modify_path = args.flag(&["--no-modify-path"]);
    args.named()?;
    let paths = &ctx.config.paths;
    for dir in PREFIX_DIRS {
        let path = if *dir == "Cellar" {
            paths.cellar.clone()
        } else {
            paths.prefix.join(dir)
        };
        std::fs::create_dir_all(&path).with_context(|| {
            format!(
                "create {}. Make the prefix writable (for example `sudo chown -R $USER {}`) and run `fm init` again",
                path.display(),
                paths.prefix.display()
            )
        })?;
    }
    std::fs::create_dir_all(&paths.cache)?;
    ui::ohai(&format!(
        "Created the directories of {}",
        paths.prefix.display()
    ));
    if no_modify_path {
        return Ok(0);
    }
    let exe = stable_exe(ctx)?;
    let line = format!("eval \"$({} shellenv)\"", exe.display());
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set; set it and run `fm init` again")?;
    let shell = std::env::var("SHELL").unwrap_or_default();
    let profile = match shell.rsplit('/').next().unwrap_or("") {
        "zsh" => home.join(".zprofile"),
        "bash" if cfg!(target_os = "macos") => home.join(".bash_profile"),
        "bash" => home.join(".bashrc"),
        "fish" => {
            ui::say(format_args!(
                "Add this line to ~/.config/fish/config.fish:\n  {} shellenv | source",
                exe.display()
            ));
            return Ok(0);
        }
        _ => home.join(".profile"),
    };
    let current = std::fs::read_to_string(&profile).unwrap_or_default();
    if current.lines().any(|existing| existing.trim() == line) {
        ui::ohai(&format!("{} already sets up fm", profile.display()));
        return Ok(0);
    }
    let mut text = current;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&line);
    text.push('\n');
    std::fs::write(&profile, text).with_context(|| format!("write {}", profile.display()))?;
    ui::ohai(&format!(
        "Added `{line}` to {}; open a new shell to use it",
        profile.display()
    ));
    Ok(0)
}

/// `gc [--dry-run]`: empty the keg store. Installed kegs are copies, so
/// the store only speeds up reinstalls; `fm cleanup` keeps recent entries.
pub fn gc(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let dry_run = args.flag(&["--dry-run", "-n"]);
    args.named()?;
    let stale = ferment_core::keg_store::stale(&ctx.config, std::time::Duration::ZERO);
    let entries = stale
        .iter()
        .filter(|p| !p.to_string_lossy().ends_with(".changed"))
        .count();
    for path in &stale {
        if dry_run {
            ui::say(format_args!("Would remove: {}", path.display()));
        } else if path.is_dir() {
            std::fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))?;
        } else {
            std::fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
        }
    }
    if entries == 0 {
        ui::say(format_args!("The keg store has no entries to remove."));
    } else if !dry_run {
        ui::ohai(&format!("Removed {entries} store entries"));
    }
    Ok(0)
}

/// `reset [-y]`: delete fm's own data (download cache, keg store, package
/// index). Installed packages stay; uninstall them first to remove them.
pub fn reset(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let yes = args.flag(&["--yes", "-y"]);
    args.named()?;
    let paths = &ctx.config.paths;
    let targets: Vec<PathBuf> = [
        paths.downloads(),
        paths.api_cache(),
        paths.cache.join("api-source"),
        ferment_core::keg_store::dir(&ctx.config),
    ]
    .into_iter()
    .filter(|path| path.exists())
    .collect();
    if targets.is_empty() {
        ui::say(format_args!("Nothing to reset - fm has no cached data."));
        return Ok(0);
    }
    if !yes && ui::mode() == ui::Mode::Agent {
        return Err(crate::agent::Failure {
            code: crate::agent::Code::ConfirmationRequired,
            message: "`fm reset` deletes fm's caches and asks first, but agent mode never asks.\nRun `fm reset --yes --agent`".into(),
        }
        .into());
    }
    if !yes {
        ui::say(format_args!(
            "This deletes fm's cached data (installed packages stay):"
        ));
        for path in &targets {
            ui::say(format_args!("  {}", path.display()));
        }
        eprint!("Continue? [y/N] ");
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .context("read the answer")?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            ui::say(format_args!("Aborted."));
            return Ok(1);
        }
    }
    for path in &targets {
        std::fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))?;
        ui::ohai(&format!("Removed {}", path.display()));
    }
    ui::say(format_args!(
        "Run `fm update` to download the package index again."
    ));
    Ok(0)
}

/// `install-alias [--remove]`: make `brew` next to fm run fm. An existing
/// `brew` that is not fm's link is never changed.
pub fn install_alias(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let remove = args.flag(&["--remove"]);
    args.named()?;
    let exe = stable_exe(ctx)?;
    let dir = exe.parent().context("find fm's directory")?;
    let alias = dir.join("brew");
    let name = exe
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("fm"));
    let ours = std::fs::read_link(&alias).is_ok_and(|target| target == name || target == exe);
    let exists = std::fs::symlink_metadata(&alias).is_ok();
    if exists && !ours {
        bail!(
            "{} exists and is not fm's alias, so fm leaves it alone. Remove it yourself if you want `brew` to run fm",
            alias.display()
        );
    }
    if remove {
        if ours {
            std::fs::remove_file(&alias).with_context(|| format!("remove {}", alias.display()))?;
            ui::ohai(&format!("Removed {}", alias.display()));
        } else {
            ui::say(format_args!("{} is not installed.", alias.display()));
        }
        return Ok(0);
    }
    if ours {
        ui::say(format_args!("{} already runs fm.", alias.display()));
        return Ok(0);
    }
    std::os::unix::fs::symlink(Path::new(&name), &alias).with_context(|| {
        format!(
            "create {}. Make {} writable and try again",
            alias.display(),
            dir.display()
        )
    })?;
    ui::ohai(&format!("{} now runs fm", alias.display()));
    Ok(0)
}
