//! Ruby flight blocks of casks (`preflight`, `postflight`,
//! `uninstall_preflight`, `uninstall_postflight`), run with ferment's Ruby
//! interpreter from the cask's Ruby file kept in the Caskroom metadata.

use super::artifacts::Env;
use anyhow::{Result, anyhow};
use std::path::PathBuf;

/// The cask's Ruby file saved at install:
/// `Caskroom/<token>/.metadata/<version>/<timestamp>/Casks/<token>.rb`.
fn ruby_file(env: &Env<'_>) -> Option<PathBuf> {
    let version_dir = super::state::metadata_dir(env.paths, env.token).join(env.version);
    let mut stamps: Vec<PathBuf> = std::fs::read_dir(&version_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("Casks").join(format!("{}.rb", env.token)))
        .filter(|path| path.is_file())
        .collect();
    stamps.sort();
    stamps.pop()
}

/// Run the `which` block of the cask. Install-time blocks need the Ruby
/// file; an uninstall block without it is reported and skipped.
pub fn run(env: &Env<'_>, which: &str) -> Result<()> {
    if env.options.dry_run {
        crate::ui::ohai(&format!("Would run the `{which}` block of {}", env.token));
        return Ok(());
    }
    let uninstalling = which.starts_with("uninstall_");
    let Some(file) = ruby_file(env) else {
        if uninstalling {
            crate::ui::warn(&format!(
                "{}: the cask's Ruby file is not in its Caskroom metadata, so its `{which}` block does not run",
                env.token
            ));
            return Ok(());
        }
        return Err(anyhow!(
            "{}: the cask has a `{which}` block but its Ruby file was not saved. Reinstall the cask with `fm reinstall --cask {}`",
            env.token,
            env.token
        ));
    };
    let source = std::fs::read_to_string(&file)
        .map_err(|error| anyhow!("read {}: {error}", file.display()))?;
    let context = ferment_rb::FlightContext {
        staged_path: env.staged.clone(),
        caskroom_path: env.paths.caskroom.join(env.token),
        appdir: env.config.dir("appdir"),
        homebrew_prefix: env.paths.prefix.clone(),
        version: env.version.to_owned(),
        verbose: false,
        env: crate::build::env::tap_environment(),
    };
    let host = crate::tap::host_for(&crate::config::Platform::detect());
    ferment_rb::run_cask_flight(&source, env.token, &host, which, &context)
        .map(|_| ())
        .map_err(|error| anyhow!("{}: the `{which}` block failed: {error}", env.token))
}
