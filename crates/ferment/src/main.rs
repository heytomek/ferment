//! `fm` / `ferment`: a fast, Homebrew-compatible package manager.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod args;
mod cmd;

use std::process::ExitCode;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut args = args::Args::parse(argv);
    let mut ctx = cmd::Ctx::new(&args);
    match cmd::dispatch(&mut ctx, &mut args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            ferment_core::ui::error(&format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}
