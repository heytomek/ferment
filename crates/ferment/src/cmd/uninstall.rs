//! uninstall commands (stub).
use super::Ctx;
use crate::args::Args;
use anyhow::Result;

pub fn uninstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn autoremove(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

