//! Cask install, uninstall and outdated (plan fm-0005). Stubs until the cask
//! engine lands.

use super::Ctx;
use anyhow::{Result, bail};
use ferment_core::install::{InstallOptions, Mode};

pub fn install(ctx: &mut Ctx, tokens: &[String], options: &InstallOptions, mode: Mode) -> Result<u8> {
    let _ = (ctx, options, mode);
    bail!("cask support is not built yet (requested: {})", tokens.join(", "))
}

pub fn uninstall(ctx: &mut Ctx, tokens: &[String], force: bool, zap: bool, dry_run: bool) -> Result<u8> {
    let _ = (ctx, force, zap, dry_run);
    bail!("cask support is not built yet (requested: {})", tokens.join(", "))
}

pub fn outdated_tokens(ctx: &mut Ctx, greedy: bool, greedy_latest: bool, greedy_auto: bool) -> Result<Vec<String>> {
    let _ = (ctx, greedy, greedy_latest, greedy_auto);
    Ok(Vec::new())
}
