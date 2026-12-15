//! `fm` / `ferment`: a fast, Homebrew-compatible package manager. Both
//! binaries call [`run`].

mod agent;
mod args;
mod cmd;
mod tui;

use std::process::ExitCode;

/// Parse the process arguments, run the command and return its exit code.
pub fn run() -> ExitCode {
    // brew.sh runs `umask go-w`: files fm creates are never group- or
    // world-writable, whatever the caller's umask.
    let old = rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o022));
    rustix::process::umask(old | rustix::fs::Mode::from_bits_truncate(0o022));
    // Started as `cc`, `clang++`, `ld`, ... from a build's wrapper
    // directory: act as brew's superenv compiler wrapper.
    let mut raw = std::env::args();
    let arg0 = raw.next().unwrap_or_default();
    let name = arg0.rsplit('/').next().unwrap_or(&arg0);
    if name == "rustc_wrapper" {
        ferment_core::build::env::rustc_wrapper(raw.collect());
    }
    if ferment_core::build::cc::is_wrapper_name(name) {
        ferment_core::build::cc::main(name, raw.collect());
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut args = args::Args::parse(argv);
    ferment_core::ui::init(args.agent, args.quiet);
    let mut ctx = cmd::Ctx::new(&args);
    // Agent mode: stdout (also of child processes) goes to a file that
    // becomes the envelope's `data`; the envelope is the only stdout line.
    let capture = if args.agent {
        if let Some(flag) = agent::json_flag(&args.command, args.first_named())
            && !args.has("--json")
        {
            args.push(flag);
        }
        agent::Capture::start().ok()
    } else {
        None
    };
    let result = cmd::dispatch(&mut ctx, &mut args);
    if let Some(capture) = capture {
        let command = if args.command.is_empty() {
            "help"
        } else {
            &args.command
        };
        return ExitCode::from(agent::finish(capture, command, &result));
    }
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            ferment_core::ui::error(&format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}
