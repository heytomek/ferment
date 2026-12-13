//! link commands (stub).
use super::Ctx;
use crate::args::Args;
use anyhow::Result;

pub fn link(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn unlink(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn pin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn unpin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

