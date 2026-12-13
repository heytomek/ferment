//! outdated commands (stub).
use super::Ctx;
use crate::args::Args;
use anyhow::Result;

pub fn outdated(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = (ctx, args);
    anyhow::bail!("not implemented yet")
}

