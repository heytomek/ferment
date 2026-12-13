//! Path and environment commands: `--prefix`, `--cellar`, `--cache`,
//! `--caskroom`, `--repository`, `--taps`, `--env`, `--version`, `config`,
//! `shellenv`, `commands`, `formulae`, `casks`.

use super::Ctx;
use crate::args::Args;
use anyhow::Result;

pub const USAGE: &str = "Example usage:
  fm search TEXT|/REGEX/
  fm info [FORMULA|CASK...]
  fm install FORMULA|CASK...
  fm update
  fm upgrade [FORMULA|CASK...]
  fm uninstall FORMULA|CASK...
  fm list [FORMULA|CASK...]

Troubleshooting:
  fm config
  fm doctor
  fm install --verbose --debug FORMULA|CASK

Further help:
  fm commands
  fm help [COMMAND]
";

pub fn prefix(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    if named.is_empty() {
        println!("{}", ctx.config.paths.prefix.display());
        return Ok(0);
    }
    for name in named {
        println!("{}", ctx.config.paths.opt().join(name).display());
    }
    Ok(0)
}

pub fn cellar(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}
pub fn cache(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn caskroom(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn repository(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn taps(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn env(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn version(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    println!("ferment {}", env!("CARGO_PKG_VERSION"));
    Ok(0)
}
pub fn config(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn shellenv(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn commands(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    for name in super::command_names() {
        println!("{name}");
    }
    Ok(0)
}
pub fn formulae(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
pub fn casks(ctx: &mut Ctx, args: &mut Args) -> Result<u8> { let _ = (ctx, args); anyhow::bail!("not implemented yet") }
