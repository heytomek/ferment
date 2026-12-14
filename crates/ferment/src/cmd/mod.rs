//! Command dispatch. Each command lives in its own file and has the signature
//! `fn(&mut Ctx, &mut Args) -> Result<u8>`, returning the process exit code.

use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::config::Config;
use ferment_core::index::Index;

mod bundle;
mod cask;
mod deps;
mod doctor;
mod info;
mod install;
mod link;
mod list;
mod maintenance;
mod misc;
mod outdated;
mod paths;
mod search;
mod self_update;
mod services;
mod tap;
mod uninstall;
mod vulns;

/// State shared by every command. The package index is opened lazily so
/// commands that never need it (such as `--prefix` or `list`) never read it.
pub struct Ctx {
    pub config: Config,
    pub verbose: bool,
    pub debug: bool,
    pub quiet: bool,
    index: Option<Index>,
}

impl Ctx {
    pub fn new(args: &Args) -> Ctx {
        Ctx {
            config: Config::from_env(),
            verbose: args.verbose,
            debug: args.debug,
            quiet: args.quiet,
            index: None,
        }
    }

    /// The package index, opened on first use.
    pub fn index(&mut self) -> Result<&Index> {
        if self.index.is_none() {
            self.index = Some(ferment_core::store::open_index(&self.config)?);
        }
        Ok(self.index.as_ref().expect("index was just opened"))
    }

    /// Drop the cached index so the next `index()` call reads a fresh one
    /// (after `update`).
    pub fn reload_index(&mut self) {
        self.index = None;
    }
}

type Command = fn(&mut Ctx, &mut Args) -> Result<u8>;

/// Every command name and alias, mapped to its implementation.
const COMMANDS: &[(&str, Command)] = &[
    ("--prefix", paths::prefix),
    ("--cellar", paths::cellar),
    ("--cache", paths::cache),
    ("--caskroom", paths::caskroom),
    ("--repository", paths::repository),
    ("--repo", paths::repository),
    ("--taps", paths::taps),
    ("--env", paths::env),
    ("environment", paths::env),
    ("--version", paths::version),
    ("-v", paths::version),
    ("config", paths::config),
    ("--config", paths::config),
    ("shellenv", paths::shellenv),
    ("commands", paths::commands),
    ("formulae", paths::formulae),
    ("casks", paths::casks),
    ("info", info::info),
    ("abv", info::info),
    ("desc", info::desc),
    ("home", info::home),
    ("homepage", info::home),
    ("search", search::search),
    ("-S", search::search),
    ("deps", deps::deps),
    ("uses", deps::uses),
    ("leaves", deps::leaves),
    ("missing", deps::missing),
    ("list", list::list),
    ("ls", list::list),
    ("outdated", outdated::outdated),
    ("install", install::install),
    ("instal", install::install),
    ("reinstall", install::reinstall),
    ("upgrade", install::upgrade),
    ("fetch", install::fetch),
    ("uninstall", uninstall::uninstall),
    ("uninstal", uninstall::uninstall),
    ("rm", uninstall::uninstall),
    ("remove", uninstall::uninstall),
    ("autoremove", uninstall::autoremove),
    ("link", link::link),
    ("ln", link::link),
    ("unlink", link::unlink),
    ("pin", link::pin),
    ("unpin", link::unpin),
    ("update", maintenance::update),
    ("up", maintenance::update),
    ("update-if-needed", maintenance::update_if_needed),
    ("cleanup", maintenance::cleanup),
    ("postinstall", install::postinstall),
    ("bundle", bundle::bundle),
    ("tap", tap::tap),
    ("untap", tap::untap),
    ("trust", tap::trust),
    ("untrust", tap::untrust),
    ("tap-info", tap::tap_info),
    ("self-update", self_update::self_update),
    ("selfupdate", self_update::self_update),
    ("post_install", install::postinstall),
    ("services", services::services),
    ("vulns", vulns::vulns),
    ("doctor", doctor::doctor),
    ("dr", doctor::doctor),
    ("tab", misc::tab),
    ("which-formula", misc::which_formula),
    ("analytics", misc::analytics),
    ("docs", misc::docs),
];

pub fn command_names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|(name, _)| *name)
}

/// The real brew of the same prefix (`<prefix>/bin/brew`, when it is not
/// ferment itself), unless `FERMENT_NO_BREW_FALLBACK` is set.
pub(crate) fn real_brew(config: &ferment_core::config::Config) -> Option<std::path::PathBuf> {
    let brew = config.paths.prefix.join("bin/brew");
    let ourselves = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    (std::env::var_os("FERMENT_NO_BREW_FALLBACK").is_none()
        && brew.is_file()
        && std::fs::canonicalize(&brew).ok() != ourselves)
        .then_some(brew)
}

pub fn dispatch(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    if args.command.is_empty() {
        if args.help {
            print!("{}", paths::USAGE);
            return Ok(0);
        }
        print!("{}", paths::USAGE);
        return Ok(1);
    }
    if args.command == "help" {
        print!("{}", paths::USAGE);
        return Ok(0);
    }
    let started = std::time::Instant::now();
    let Some((_, run)) = COMMANDS.iter().find(|(name, _)| *name == args.command) else {
        // Commands ferment does not implement (`edit`, `audit`, `livecheck`,
        // `cat`, external `brew-*` commands, ...) run with the real brew of
        // the same prefix when one is installed.
        if let Some(brew) = real_brew(&ctx.config) {
            let status = std::process::Command::new(&brew)
                .args(std::env::args_os().skip(1))
                .status()
                .with_context(|| format!("run {} for `{}`", brew.display(), args.command))?;
            return Ok(status.code().map_or(1, |code| code.clamp(0, 255) as u8));
        }
        bail!(
            "Invalid usage: Unknown command: fm {}\nRun `fm commands` to list the commands ferment supports",
            args.command
        );
    };
    let result = run(ctx, args);
    if ctx.debug {
        eprintln!(
            "==> fm {} finished in {:.1?}",
            args.command,
            started.elapsed()
        );
    }
    result
}
