//! install commands (stub).
use super::Ctx;
use crate::args::Args;
use anyhow::Result;

pub fn install(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn reinstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn upgrade(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn fetch(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

pub fn postinstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

