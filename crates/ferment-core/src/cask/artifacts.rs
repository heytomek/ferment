//! Install and remove one artifact, with brew's rules and messages.
//!
//! "Moved" artifacts (app, font, suite, prefpane, ...) are moved to their
//! target and the staged path becomes a symlink to the target. "Symlinked"
//! artifacts (binary, manpage, completions) are symlinks from the target to
//! the staged file. Commands that need root or change the user session go
//! through [`super::system`].

use super::record::{Artifact, moved_kind};
use super::system::{self, SysCommand};
use super::{CaskConfig, CaskOptions, guard};
use crate::config::Paths;
use crate::ui;
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Everything an artifact needs to know about the cask being handled.
pub struct Env<'a> {
    pub paths: &'a Paths,
    pub token: &'a str,
    pub version: &'a str,
    /// `Caskroom/<token>/<version>`.
    pub staged: PathBuf,
    pub config: &'a CaskConfig,
    pub options: &'a CaskOptions,
    pub home: PathBuf,
    pub auto_updates: bool,
    /// A temporary directory for scripts and steps.
    pub temp: PathBuf,
    /// Set during uninstall and zap: missing targets are not errors.
    pub skip_missing: bool,
    /// Set while an upgrade or reinstall removes the old version.
    pub upgrading: bool,
}

/// brew's article for an English artifact name.
fn article(name: &str) -> &'static str {
    if name.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl Env<'_> {
    /// A source path from the record: absolute stays, else inside the
    /// staged path.
    pub fn source(&self, text: &str) -> Result<PathBuf> {
        if text.starts_with('/') {
            Ok(PathBuf::from(text))
        } else {
            super::inside(&self.staged, text)
        }
    }

    /// A target from the record: `~` expands, absolute stays, relative is
    /// inside `dir`.
    pub fn resolve(&self, text: &str, dir: &Path) -> PathBuf {
        let path = super::record::expand_tilde(text, &self.home);
        if path.is_absolute() {
            path
        } else {
            dir.join(path)
        }
    }

    /// The target of a moved artifact.
    pub fn moved_target(&self, artifact: &Artifact) -> Result<PathBuf> {
        let (dir_key, name) = moved_kind(&artifact.key).context("not a moved artifact")?;
        let source = self.source(artifact.source()?)?;
        Ok(match (artifact.target(), dir_key) {
            (Some(target), Some(key)) => self.resolve(target, &self.config.dir(key)),
            (Some(target), None) => {
                let path = super::record::expand_tilde(target, &self.home);
                if !path.is_absolute() {
                    bail!(
                        "the {name} target `{target}` must be absolute or start with `~`. The cask record is malformed; report it"
                    );
                }
                path
            }
            (None, Some(key)) => self.config.dir(key).join(
                source
                    .file_name()
                    .context("the artifact source has no file name")?,
            ),
            (None, None) => bail!(
                "the {name} stanza needs a `target:`. The cask record is malformed; report it"
            ),
        })
    }

    /// The source and target of a symlinked artifact, and its English name.
    pub fn link_paths(&self, artifact: &Artifact) -> Result<(PathBuf, PathBuf, &'static str)> {
        let text = artifact.source()?;
        let source = if artifact.key == "command_wrapper" {
            super::inside(&self.staged.join(".homebrew-command-wrappers"), text)?
        } else {
            self.source(text)?
        };
        let file_name = display_name(&source);
        let stem = source
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let prefix = &self.paths.prefix;
        Ok(match artifact.key.as_str() {
            "binary" | "command_wrapper" => {
                let name = if artifact.key == "binary" {
                    "Binary"
                } else {
                    "Command Wrapper"
                };
                (
                    source,
                    self.resolve(artifact.target().unwrap_or(&file_name), &prefix.join("bin")),
                    name,
                )
            }
            "manpage" => {
                let section = manpage_section(&file_name).with_context(|| {
                    format!("`{file_name}` is not a valid man page name (it must end in .1 to .8, .n or .l, optionally .gz). Report the cask")
                })?;
                let target = prefix
                    .join("share/man")
                    .join(format!("man{section}"))
                    .join(&file_name);
                (source, target, "Manpage")
            }
            "bash_completion" => {
                let name = artifact
                    .target()
                    .map(str::to_owned)
                    .unwrap_or_else(|| stem.trim_end_matches(".bash").to_owned());
                (
                    source,
                    prefix.join("etc/bash_completion.d").join(name),
                    "Bash Completion",
                )
            }
            "zsh_completion" => {
                let name = artifact.target().map(str::to_owned).unwrap_or_else(|| {
                    let stem = stem.trim_end_matches(".zsh");
                    if stem.starts_with('_') {
                        stem.to_owned()
                    } else {
                        format!("_{stem}")
                    }
                });
                (
                    source,
                    prefix.join("share/zsh/site-functions").join(name),
                    "Zsh Completion",
                )
            }
            "fish_completion" => {
                let name = artifact
                    .target()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{}.fish", stem.trim_end_matches(".fish")));
                (
                    source,
                    prefix.join("share/fish/vendor_completions.d").join(name),
                    "Fish Completion",
                )
            }
            "pwsh_completion" => {
                let name = artifact
                    .target()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("_{}.ps1", stem.trim_start_matches('_')));
                (
                    source,
                    prefix.join("share/pwsh/completions").join(name),
                    "PowerShell Completion",
                )
            }
            other => bail!("`{other}` is not a symlinked artifact"),
        })
    }
}

/// The man section from a file name: `x.1`, `x.8.gz`, `x.n`.
pub fn manpage_section(name: &str) -> Option<&str> {
    let name = name.strip_suffix(".gz").unwrap_or(name);
    let (_, section) = name.rsplit_once('.')?;
    matches!(
        section,
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "n" | "l"
    )
    .then_some(section)
}

/// Move `from` to `to`, copying across volumes with `ditto` on macOS and
/// `cp -pR` elsewhere (Linux has no `ditto`; brew's `Moved` uses `cp -pR`).
fn move_path(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "create {}. Check that you can write to it",
                parent.display()
            )
        })?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            let mut command = if cfg!(target_os = "macos") {
                std::process::Command::new("/usr/bin/ditto")
            } else {
                let mut command = std::process::Command::new("cp");
                command.arg("-pR");
                command
            };
            let status = command
                .arg(from)
                .arg(to)
                .status()
                .with_context(|| format!("start {:?}", command.get_program()))?;
            if !status.success() {
                bail!(
                    "could not copy {} to {}. Check that you can write there",
                    from.display(),
                    to.display()
                );
            }
            remove_path(from).with_context(|| format!("remove {} after copying it", from.display()))
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "move {} to {}. Check that you can write to {}",
                from.display(),
                to.display(),
                to.parent().unwrap_or(to).display()
            )
        }),
    }
}

fn remove_path(path: &Path) -> Result<()> {
    guard(path)?;
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        crate::install::make_writable_and_remove(path)
    } else {
        std::fs::remove_file(path)
    }
    .with_context(|| {
        format!(
            "remove {}. Remove it yourself, for example with `sudo rm -rf '{}'`",
            path.display(),
            path.display()
        )
    })
}

/// `CFBundleShortVersionString` and `CFBundleVersion` of a bundle.
pub fn bundle_versions(bundle: &Path) -> Option<(String, String)> {
    let plist = bundle.join("Contents/Info.plist");
    let read = |key: &str| -> Option<String> {
        let output = std::process::Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(&plist)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    plist.is_file().then(|| {
        (
            read("CFBundleShortVersionString").unwrap_or_default(),
            read("CFBundleVersion").unwrap_or_default(),
        )
    })
}

/// Install one artifact. Returns `true` when an existing target was adopted
/// (adopted artifacts are not rolled back on failure).
pub fn install(env: &Env<'_>, artifact: &Artifact) -> Result<bool> {
    let key = artifact.key.as_str();
    if let Some((_, name)) = moved_kind(key) {
        return install_moved(env, artifact, name);
    }
    match key {
        "binary" | "command_wrapper" if !env.options.binaries => {}
        "command_wrapper" => {
            write_command_wrapper(env, artifact)?;
            let (source, target, name) = env.link_paths(artifact)?;
            link(env, &source, &target, name, true)?;
        }
        "binary" | "manpage" | "bash_completion" | "zsh_completion" | "fish_completion"
        | "pwsh_completion" => {
            let (source, target, name) = env.link_paths(artifact)?;
            link(env, &source, &target, name, key == "binary")?;
        }
        "generate_completions_from_executable" => generate_completions(env, artifact)?,
        "pkg" => install_pkg(env, artifact)?,
        "installer" => run_installer(env, artifact)?,
        "generated_script" => write_generated_script(env, artifact)?,
        "preflight_steps" | "postflight_steps" => super::steps::run(env, artifact)?,
        "preflight" | "postflight" => super::flight::run(env, key)?,
        // Uninstall-time stanzas.
        _ => {}
    }
    Ok(false)
}

/// Remove one artifact (the uninstall phase).
pub fn uninstall(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    let key = artifact.key.as_str();
    if let Some((_, name)) = moved_kind(key) {
        return uninstall_moved(env, artifact, name);
    }
    match key {
        "binary" | "command_wrapper" | "manpage" | "bash_completion" | "zsh_completion"
        | "fish_completion" | "pwsh_completion" => {
            let (_, target, name) = env.link_paths(artifact)?;
            unlink(env, &target, name)?;
        }
        "generate_completions_from_executable" => {
            for CompletionRun { file: path, .. } in completion_plan(env, artifact)? {
                if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                    if env.options.dry_run {
                        crate::ui::say(format_args!("Would remove {}", path.display()));
                    } else {
                        remove_path(&path)?;
                    }
                }
            }
        }
        "preflight_steps" | "postflight_steps" => super::steps::undo_symlinks(env, artifact)?,
        "uninstall_preflight" | "uninstall_postflight" => super::flight::run(env, key)?,
        "uninstall_preflight_steps" | "uninstall_postflight_steps" => {
            super::steps::run(env, artifact)?
        }
        _ => {}
    }
    Ok(())
}

fn install_moved(env: &Env<'_>, artifact: &Artifact, name: &str) -> Result<bool> {
    let source = env.source(artifact.source()?)?;
    let target = env.moved_target(artifact)?;
    guard(&target)?;
    if source.symlink_metadata().is_err() {
        bail!(
            "It seems the {name} source '{}' is not there.",
            source.display()
        );
    }
    if let Ok(meta) = target.symlink_metadata() {
        let empty_dir = meta.is_dir()
            && std::fs::read_dir(&target).is_ok_and(|mut entries| entries.next().is_none());
        if empty_dir && !source.is_dir() {
            std::fs::remove_dir(&target)?;
        } else if env.options.adopt {
            ui::ohai(&format!(
                "Adopting existing {name} at '{}'",
                target.display()
            ));
            if !env.auto_updates && artifact.key == "app" {
                let (new, old) = (bundle_versions(&source), bundle_versions(&target));
                if new != old {
                    bail!(
                        "It seems the existing {name} is different from the one being installed."
                    );
                }
            }
            remove_path(&source)?;
            std::os::unix::fs::symlink(&target, &source)
                .with_context(|| format!("link {} to {}", source.display(), target.display()))?;
            return Ok(true);
        } else if env.options.force {
            ui::warn(&format!(
                "It seems there is already {} {name} at '{}'; overwriting.",
                article(name),
                target.display()
            ));
            ui::ohai(&format!("Removing {name} '{}'", target.display()));
            remove_path(&target)?;
        } else {
            bail!(
                "It seems there is already {} {name} at '{}'.\nMove it away, adopt it with `fm install --cask --adopt {}`, or replace it with `fm install --cask --force {}`",
                article(name),
                target.display(),
                env.token,
                env.token
            );
        }
    }
    ui::ohai(&format!(
        "Moving {name} '{}' to '{}'",
        display_name(&source),
        target.display()
    ));
    move_path(&source, &target)?;
    std::os::unix::fs::symlink(&target, &source)
        .with_context(|| format!("link {} to {}", source.display(), target.display()))?;
    match artifact.key.as_str() {
        "qlplugin" => {
            let _ = system::run(&SysCommand::new("/usr/bin/qlmanage", &["-r"]), false, false);
        }
        "mdimporter" => {
            let _ = system::run(
                &SysCommand::new("/usr/bin/mdimport", &["-r"]).arg(target.to_string_lossy()),
                false,
                false,
            );
        }
        "keyboard_layout" => {
            system::run(&keyboard_cache_purge(), false, false)?;
        }
        _ => {}
    }
    Ok(false)
}

/// brew's keyboard layout cache purge (needs root).
pub fn keyboard_cache_purge() -> SysCommand {
    SysCommand::new(
        "/bin/sh",
        &[
            "-c",
            "/bin/rm -f -- /System/Library/Caches/com.apple.IntlDataCache.le*",
        ],
    )
    .sudo(true)
}

fn uninstall_moved(env: &Env<'_>, artifact: &Artifact, name: &str) -> Result<()> {
    let source = env.source(artifact.source()?)?;
    let target = env.moved_target(artifact)?;
    guard(&target)?;
    let source_is_our_link = std::fs::read_link(&source).is_ok_and(|link| link == target);
    if !source_is_our_link
        && source.symlink_metadata().is_ok()
        && !source.is_symlink()
        && !env.options.force
    {
        bail!(
            "It seems there is already {} {name} at '{}'. Remove it, or run `fm uninstall --cask --force {}`",
            article(name),
            source.display(),
            env.token
        );
    }
    if target.symlink_metadata().is_err() {
        if env.skip_missing || env.options.force {
            if source.is_symlink() && !env.options.dry_run {
                let _ = std::fs::remove_file(&source);
            }
            return Ok(());
        }
        bail!(
            "It seems the {name} source '{}' is not there.",
            target.display()
        );
    }
    if env.options.dry_run {
        crate::ui::say(format_args!("Would remove {name} '{}'", target.display()));
        return Ok(());
    }
    ui::ohai(&format!(
        "Backing up {name} '{}' to '{}'",
        display_name(&target),
        source.display()
    ));
    if source.symlink_metadata().is_ok() {
        remove_path(&source)?;
    }
    ui::ohai(&format!("Removing {name} '{}'", target.display()));
    move_path(&target, &source)
}

/// Link `target` → `source` with brew's conflict rules.
fn link(
    env: &Env<'_>,
    source: &Path,
    target: &Path,
    name: &str,
    make_executable: bool,
) -> Result<()> {
    guard(target)?;
    if let Ok(meta) = target.symlink_metadata() {
        let current = std::fs::read_link(target).ok();
        match current {
            Some(current) if current == source => {
                ui::ohai(&format!(
                    "{name} '{}' is already linked to '{}'",
                    display_name(source),
                    target.display()
                ));
                return Ok(());
            }
            Some(current)
                if current.starts_with(env.paths.caskroom.join(env.token))
                    && (env.options.force || env.options.adopt) =>
            {
                remove_path(target)?
            }
            Some(current) if current.starts_with(&env.paths.cellar) => {
                let formula = current
                    .strip_prefix(&env.paths.cellar)
                    .ok()
                    .and_then(|rest| rest.iter().next())
                    .map(|part| part.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui::warn(&format!(
                    "It seems there is already {} {name} at '{}' from formula {formula}; skipping link.",
                    article(name),
                    target.display()
                ));
                return Ok(());
            }
            _ => {
                let _ = meta;
                bail!(
                    "It seems there is already {} {name} at '{}'.\nRemove it (`rm '{}'`) and run the command again",
                    article(name),
                    target.display(),
                    target.display()
                );
            }
        }
    }
    ui::ohai(&format!(
        "Linking {name} '{}' to '{}'",
        display_name(source),
        target.display()
    ));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "create {}. Check that you can write to it",
                parent.display()
            )
        })?;
    }
    std::os::unix::fs::symlink(source, target)
        .with_context(|| format!("link {} to {}", target.display(), source.display()))?;
    if make_executable && let Ok(meta) = std::fs::metadata(source) {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode();
        if meta.is_file() && mode & 0o111 != 0o111 {
            std::fs::set_permissions(source, std::fs::Permissions::from_mode(mode | 0o111))
                .with_context(|| format!("make {} executable", source.display()))?;
        }
    }
    Ok(())
}

fn unlink(env: &Env<'_>, target: &Path, name: &str) -> Result<()> {
    let Ok(link) = std::fs::read_link(target) else {
        return Ok(());
    };
    if link.starts_with(&env.paths.cellar) {
        return Ok(());
    }
    if env.options.dry_run {
        crate::ui::say(format_args!("Would unlink {name} '{}'", target.display()));
        return Ok(());
    }
    ui::ohai(&format!("Unlinking {name} '{}'", target.display()));
    remove_path(target)
}

/// `#!/bin/bash\nKEY="value" exec "<executable>" <args> "$@"`, or `content:`.
pub fn command_wrapper_script(
    executable: &str,
    args: &[String],
    env: &[(String, String)],
) -> String {
    let quote = |text: &str| {
        if !text.is_empty()
            && text
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "-_./=:@%+,".contains(ch))
        {
            text.to_owned()
        } else {
            format!("'{}'", text.replace('\'', r"'\''"))
        }
    };
    let mut line = String::new();
    for (key, value) in env {
        line.push_str(&format!(
            "{key}=\"{}\" ",
            value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
                .replace('`', "\\`")
        ));
    }
    line.push_str(&format!("exec \"{executable}\""));
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    format!("#!/bin/bash\n{line} \"$@\"\n")
}

fn write_command_wrapper(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    let name = artifact.source()?;
    let path = super::inside(&env.staged.join(".homebrew-command-wrappers"), name)?;
    let content = match artifact.kwargs.get("content").and_then(Value::as_str) {
        Some(content) => content.to_owned(),
        None => {
            let executable = artifact
                .kwargs
                .get("executable")
                .and_then(Value::as_str)
                .context("the command_wrapper stanza has no executable")?;
            let executable = env.source(executable)?;
            let args: Vec<String> = artifact
                .kwargs
                .get("args")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let vars: Vec<(String, String)> = artifact
                .kwargs
                .get("env")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .map(|(key, value)| {
                            (key.clone(), value.as_str().unwrap_or_default().to_owned())
                        })
                        .collect()
                })
                .unwrap_or_default();
            command_wrapper_script(&executable.to_string_lossy(), &args, &vars)
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A restored upgrade brings the old wrapper back read-only (0555).
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, content).with_context(|| format!("write {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555))?;
    Ok(())
}

/// One shell's completion generation: the command to run, the completion
/// file its output becomes, and extra environment.
pub struct CompletionRun {
    pub command: Vec<String>,
    pub file: PathBuf,
    pub env: Vec<(String, String)>,
}

/// For `generate_completions_from_executable`: one run per shell.
pub fn completion_plan(env: &Env<'_>, artifact: &Artifact) -> Result<Vec<CompletionRun>> {
    let mut words: Vec<String> = artifact
        .args
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    if words.is_empty() {
        bail!("the generate_completions_from_executable stanza has no executable. Report the cask");
    }
    let executable = env.source(&words[0])?;
    words[0] = executable.to_string_lossy().into_owned();
    let format = artifact
        .kwargs
        .get("shell_parameter_format")
        .and_then(Value::as_str);
    let base = artifact
        .kwargs
        .get("base_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| display_name(&executable));
    let shells: Vec<String> = match artifact.kwargs.get("shells").and_then(Value::as_array) {
        Some(list) => list
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        None if format == Some("cobra") => {
            ["bash", "zsh", "fish", "pwsh"].map(str::to_owned).to_vec()
        }
        None => ["bash", "zsh", "fish"].map(str::to_owned).to_vec(),
    };
    let prefix = &env.paths.prefix;
    let upper = base.to_uppercase().replace('-', "_");
    let mut plan = Vec::new();
    for shell in shells {
        let file = match shell.as_str() {
            "bash" => prefix.join("etc/bash_completion.d").join(&base),
            "zsh" => prefix
                .join("share/zsh/site-functions")
                .join(format!("_{base}")),
            "fish" => prefix
                .join("share/fish/vendor_completions.d")
                .join(format!("{base}.fish")),
            "pwsh" => prefix
                .join("share/pwsh/completions")
                .join(format!("_{base}.ps1")),
            other => bail!(
                "the cask asks for completions for the shell `{other}`; only bash, zsh, fish and pwsh are known. Report the cask"
            ),
        };
        let mut command = words.clone();
        let mut extra = vec![("SHELL".to_owned(), shell.clone())];
        match format {
            None => command.push(shell.clone()),
            Some("flag") => command.push(format!("--{shell}")),
            Some("arg") => command.push(format!("--shell={shell}")),
            Some("none") => {}
            Some("cobra") => command.extend([
                "completion".to_owned(),
                if shell == "pwsh" {
                    "powershell".to_owned()
                } else {
                    shell.clone()
                },
            ]),
            Some("clap") => extra.push(("COMPLETE".to_owned(), shell.clone())),
            Some("click") => extra.push((format!("_{upper}_COMPLETE"), format!("{shell}_source"))),
            Some("typer") => {
                extra.push((format!("_{upper}_COMPLETE"), format!("complete_{shell}")))
            }
            Some(custom) => command.push(format!("{custom}{shell}")),
        }
        plan.push(CompletionRun {
            command,
            file,
            env: extra,
        });
    }
    Ok(plan)
}

fn generate_completions(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    let plan = completion_plan(env, artifact)?;
    let Some(CompletionRun { command: first, .. }) = plan.first() else {
        return Ok(());
    };
    if !env.options.run_scripts {
        ui::warn(&format!(
            "Skipping shell completions generated by running `{}`: FERMENT_CASK_NO_SCRIPTS is set. Unset it and reinstall to generate them",
            first[0]
        ));
        return Ok(());
    }
    for CompletionRun {
        command,
        file,
        env: extra,
    } in plan
    {
        guard(&file)?;
        // A symlink here belongs to a formula; writing would change its keg.
        if file.is_symlink() {
            ui::warn(&format!(
                "{} is a link that another package owns; skipping its completions.",
                file.display()
            ));
            continue;
        }
        let output = std::process::Command::new(&command[0])
            .args(&command[1..])
            .envs(
                extra
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .stdin(std::process::Stdio::null())
            .output();
        match output {
            Ok(output) if output.status.success() && !output.stdout.is_empty() => {
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&file, &output.stdout)
                    .with_context(|| format!("write {}", file.display()))?;
            }
            _ => ui::warn(&format!(
                "Could not generate completions with `{}`; skipping {}.",
                command.join(" "),
                file.display()
            )),
        }
    }
    Ok(())
}

/// `choices:` as the XML property list `installer -applyChoiceChangesXML` reads.
pub fn choices_plist(choices: &[Value]) -> String {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<array>\n",
    );
    for choice in choices {
        let Some(map) = choice.as_object() else {
            continue;
        };
        out.push_str("\t<dict>\n");
        for (key, value) in map {
            out.push_str(&format!("\t\t<key>{}</key>\n", escape(key)));
            match value {
                Value::Number(number) => {
                    out.push_str(&format!("\t\t<integer>{number}</integer>\n"))
                }
                Value::Bool(flag) => out.push_str(if *flag {
                    "\t\t<true/>\n"
                } else {
                    "\t\t<false/>\n"
                }),
                other => out.push_str(&format!(
                    "\t\t<string>{}</string>\n",
                    escape(other.as_str().unwrap_or_default())
                )),
            }
        }
        out.push_str("\t</dict>\n");
    }
    out.push_str("</array>\n</plist>\n");
    out
}

/// brew's `pkg` command line.
pub fn pkg_command(pkg: &Path, choices: Option<&Path>, user: &str, verbose: bool) -> SysCommand {
    let mut command = SysCommand::new("/usr/sbin/installer", &["-pkg"])
        .arg(pkg.to_string_lossy())
        .arg("-target")
        .arg("/")
        .sudo(true);
    for key in ["LOGNAME", "USER", "USERNAME"] {
        command.env.push((key.to_owned(), user.to_owned()));
    }
    if verbose {
        command = command.arg("-verboseR");
    }
    if let Some(choices) = choices {
        command = command
            .arg("-applyChoiceChangesXML")
            .arg(choices.to_string_lossy());
    }
    command
}

fn install_pkg(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    let pkg = env.source(artifact.source()?)?;
    if pkg.symlink_metadata().is_err() {
        let found: Vec<String> = std::fs::read_dir(&env.staged)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| format!("'{}'", entry.path().display()))
                    .collect()
            })
            .unwrap_or_default();
        bail!(
            "Could not find PKG source file '{}', found {} instead.",
            pkg.display(),
            super::record::sentence(&found)
        );
    }
    ui::ohai(&format!(
        "Running installer for {} with `sudo` (which may request your password)...",
        env.token
    ));
    let choices = artifact.kwargs.get("choices").and_then(Value::as_array);
    let choices_file = match choices {
        Some(list) => {
            let path = env.temp.join(format!("{}-choices.xml", env.token));
            std::fs::write(&path, choices_plist(list))
                .with_context(|| format!("write {}", path.display()))?;
            Some(path)
        }
        None => None,
    };
    let user = std::env::var("USER").unwrap_or_default();
    system::run_checked(
        &pkg_command(&pkg, choices_file.as_deref(), &user, env.options.verbose),
        env.options.dry_run,
        true,
    )?;
    Ok(())
}

/// A script stanza (`installer script:`, uninstall `script:`) as a command.
/// A plain string is the executable.
pub fn script_command(env: &Env<'_>, script: &Value) -> Result<(SysCommand, bool, bool)> {
    let (executable, map) = match script {
        Value::String(text) => (text.as_str(), None),
        Value::Object(map) => (
            map.get("executable")
                .and_then(Value::as_str)
                .context("the script stanza has no executable. Report the cask")?,
            Some(map),
        ),
        _ => bail!("the script stanza is malformed. Report the cask"),
    };
    let path = if executable.contains('/') {
        env.source(executable)?
    } else {
        PathBuf::from(executable)
    };
    let get = |key: &str| map.and_then(|map| map.get(key));
    let mut command = SysCommand::new(&path.to_string_lossy(), &[]);
    if let Some(args) = get("args").and_then(Value::as_array) {
        command.args.extend(
            args.iter()
                .filter_map(|arg| arg.as_str().map(str::to_owned)),
        );
    }
    command.sudo = get("sudo").and_then(Value::as_bool).unwrap_or(false);
    command.input = match get("input") {
        Some(Value::String(text)) => Some(format!("{text}\n")),
        Some(Value::Array(lines)) => Some(
            lines
                .iter()
                .filter_map(Value::as_str)
                .map(|line| format!("{line}\n"))
                .collect(),
        ),
        _ => None,
    };
    let prefix = &env.paths.prefix;
    command.env.push((
        "PATH".to_owned(),
        format!(
            "{}:{}:{}",
            prefix.join("bin").display(),
            prefix.join("sbin").display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    ));
    let must_succeed = get("must_succeed").and_then(Value::as_bool).unwrap_or(true);
    let print_stderr = get("print_stderr").and_then(Value::as_bool).unwrap_or(true);
    Ok((command, must_succeed, print_stderr))
}

fn run_installer(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    if let Some(manual) = artifact.kwargs.get("manual").and_then(Value::as_str) {
        let path = env.source(manual)?;
        crate::ui::say(format_args!(
            "Cask {} only provides a manual installer. To run it and complete the installation:\n  open '{}'",
            env.token,
            path.display()
        ));
        return Ok(());
    }
    let Some(script) = artifact.kwargs.get("script") else {
        return Ok(());
    };
    let (command, must_succeed, _) = script_command(env, script)?;
    ui::ohai(&format!("Running installer script '{}'", command.program));
    if !env.options.run_scripts && !env.options.dry_run {
        bail!(
            "{} needs to run its installer script {}, but FERMENT_CASK_NO_SCRIPTS is set. Unset it to install this cask",
            env.token,
            command.program
        );
    }
    let program = Path::new(&command.program);
    if program.is_file() && !env.options.dry_run {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(program)?.permissions().mode();
        let _ = std::fs::set_permissions(program, std::fs::Permissions::from_mode(mode | 0o111));
    }
    let ran = system::run(&command, env.options.dry_run, true)?;
    if must_succeed && !ran.success {
        bail!(
            "the installer script {} of {} failed. Run it yourself to see why: {}",
            command.program,
            env.token,
            command.display()
        );
    }
    Ok(())
}

fn write_generated_script(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    let path = super::inside(&env.staged, artifact.source()?)?;
    let content = artifact
        .kwargs
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut current = env.staged.clone();
    for part in path.strip_prefix(&env.staged).unwrap_or(&path).iter() {
        current.push(part);
        if current.is_symlink() {
            bail!(
                "the generated script path {} goes through a symlink. Report the cask",
                path.display()
            );
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o755)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(content.as_bytes())?;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::record::Placeholders;
    use super::*;
    use serde_json::json;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        paths: Paths,
        config: CaskConfig,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let platform = crate::config::Platform::detect();
        let paths = Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(root.join("prefix")),
            "HOMEBREW_CACHE" => Some(root.join("cache")),
            _ => None,
        });
        let mut config = CaskConfig::defaults(&root.join("home"));
        config.explicit.insert(
            "appdir".into(),
            root.join("Applications")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        Fixture {
            _dir: dir,
            root,
            paths,
            config,
        }
    }

    fn env<'a>(fixture: &'a Fixture, options: &'a CaskOptions) -> Env<'a> {
        let staged = fixture.paths.caskroom.join("demo/1.0");
        std::fs::create_dir_all(&staged).unwrap();
        Env {
            paths: &fixture.paths,
            token: "demo",
            version: "1.0",
            staged,
            config: &fixture.config,
            options,
            home: fixture.root.join("home"),
            auto_updates: false,
            temp: fixture.root.clone(),
            skip_missing: false,
            upgrading: false,
        }
    }

    fn artifact(tuple: Value, fixture: &Fixture) -> Artifact {
        let placeholders = Placeholders {
            appdir: fixture.config.dir("appdir").to_string_lossy().into_owned(),
            prefix: fixture.paths.prefix.to_string_lossy().into_owned(),
            cellar: fixture.paths.cellar.to_string_lossy().into_owned(),
            home: fixture.root.join("home").to_string_lossy().into_owned(),
        };
        Artifact::from_api(&tuple, &placeholders).unwrap()
    }

    #[test]
    fn app_moves_out_and_back() {
        let fixture = fixture();
        let options = CaskOptions::default();
        let env = env(&fixture, &options);
        std::fs::create_dir_all(env.staged.join("Demo.app/Contents")).unwrap();
        std::fs::write(env.staged.join("Demo.app/Contents/Info.plist"), b"x").unwrap();
        let app = artifact(json!([":app", ["Demo.app"]]), &fixture);
        assert!(!install(&env, &app).unwrap());
        let target = fixture.root.join("Applications/Demo.app");
        assert!(target.join("Contents/Info.plist").is_file());
        assert_eq!(
            std::fs::read_link(env.staged.join("Demo.app")).unwrap(),
            target
        );
        // A second install finds the app already there.
        std::fs::remove_file(env.staged.join("Demo.app")).unwrap();
        std::fs::create_dir_all(env.staged.join("Demo.app")).unwrap();
        let error = install(&env, &app).unwrap_err().to_string();
        assert!(
            error.contains("It seems there is already an App at"),
            "{error}"
        );
        std::fs::remove_dir_all(env.staged.join("Demo.app")).unwrap();
        std::os::unix::fs::symlink(&target, env.staged.join("Demo.app")).unwrap();
        uninstall(&env, &app).unwrap();
        assert!(!target.exists());
        assert!(env.staged.join("Demo.app/Contents/Info.plist").is_file());
    }

    #[test]
    fn binary_links_and_respects_foreign_files() {
        let fixture = fixture();
        let options = CaskOptions::default();
        let env = env(&fixture, &options);
        std::fs::write(env.staged.join("op"), b"#!/bin/sh\n").unwrap();
        let binary = artifact(json!([":binary", ["op"]]), &fixture);
        install(&env, &binary).unwrap();
        let target = fixture.paths.prefix.join("bin/op");
        assert_eq!(std::fs::read_link(&target).unwrap(), env.staged.join("op"));
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(env.staged.join("op"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        // Linking again is a no-op.
        install(&env, &binary).unwrap();
        uninstall(&env, &binary).unwrap();
        assert!(target.symlink_metadata().is_err());
        std::fs::write(&target, b"foreign").unwrap();
        assert!(
            install(&env, &binary)
                .unwrap_err()
                .to_string()
                .contains("already a Binary")
        );
        // A foreign regular file is never removed by uninstall.
        uninstall(&env, &binary).unwrap();
        assert!(target.is_file());
    }

    #[test]
    fn symlink_targets_follow_brew_names() {
        let fixture = fixture();
        let options = CaskOptions::default();
        let env = env(&fixture, &options);
        let prefix = &fixture.paths.prefix;
        let cases = [
            (
                json!([":manpage", ["$APPDIR/X.app/x.1.gz"]]),
                prefix.join("share/man/man1/x.1.gz"),
            ),
            (
                json!([":bash_completion", ["docker.bash-completion"]]),
                prefix.join("etc/bash_completion.d/docker"),
            ),
            (
                json!([":zsh_completion", ["docker.zsh-completion"]]),
                prefix.join("share/zsh/site-functions/_docker"),
            ),
            (
                json!([":zsh_completion", ["_docker"]]),
                prefix.join("share/zsh/site-functions/_docker"),
            ),
            (
                json!([":fish_completion", ["x.fish"]]),
                prefix.join("share/fish/vendor_completions.d/x.fish"),
            ),
            (
                json!([":binary", ["bin/tool"], {":target": "tool2"}]),
                prefix.join("bin/tool2"),
            ),
            (
                json!([":command_wrapper", ["firefox"], {":executable": "$APPDIR/Firefox.app/Contents/MacOS/firefox"}]),
                prefix.join("bin/firefox"),
            ),
        ];
        for (tuple, expected) in cases {
            let (_, target, _) = env.link_paths(&artifact(tuple, &fixture)).unwrap();
            assert_eq!(target, expected);
        }
        assert!(manpage_section("x.9").is_none());
        let font = artifact(json!([":font", ["ttf/FiraCode-Bold.ttf"]]), &fixture);
        let fonts = if cfg!(target_os = "macos") {
            "home/Library/Fonts"
        } else {
            "home/.local/share/fonts"
        };
        assert_eq!(
            env.moved_target(&font).unwrap(),
            fixture.root.join(fonts).join("FiraCode-Bold.ttf")
        );
        let generic = artifact(
            json!([":artifact", ["x"], {":target": "/$HOME/Library/X"}]),
            &fixture,
        );
        assert_eq!(
            env.moved_target(&generic).unwrap(),
            fixture.root.join("home/Library/X")
        );
    }

    #[test]
    fn completion_commands_per_format() {
        let fixture = fixture();
        let options = CaskOptions::default();
        let env = env(&fixture, &options);
        let plain = artifact(
            json!([":generate_completions_from_executable", ["op", "completion"], {":shells": [":bash", ":zsh"]}]),
            &fixture,
        );
        let plan = completion_plan(&env, &plain).unwrap();
        assert_eq!(
            plan[0].command,
            [
                env.staged.join("op").to_string_lossy().into_owned(),
                "completion".into(),
                "bash".into()
            ]
        );
        assert_eq!(
            plan[0].file,
            fixture.paths.prefix.join("etc/bash_completion.d/op")
        );
        assert_eq!(
            plan[1].file,
            fixture.paths.prefix.join("share/zsh/site-functions/_op")
        );
        let cobra = artifact(
            json!([":generate_completions_from_executable", ["/opt/x/apx"], {":shell_parameter_format": ":cobra"}]),
            &fixture,
        );
        let plan = completion_plan(&env, &cobra).unwrap();
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[3].command, ["/opt/x/apx", "completion", "powershell"]);
        assert_eq!(
            plan[3].file,
            fixture.paths.prefix.join("share/pwsh/completions/_apx.ps1")
        );
    }

    #[test]
    fn pkg_and_script_command_lines() {
        let command = pkg_command(
            Path::new("/C/x/1.0/My.pkg"),
            Some(Path::new("/t/choices.xml")),
            "me",
            false,
        );
        assert_eq!(
            command.display(),
            "/usr/bin/sudo -u root -E LOGNAME=me USER=me USERNAME=me -- /usr/sbin/installer -pkg /C/x/1.0/My.pkg -target / -applyChoiceChangesXML /t/choices.xml"
        );
        let plist = choices_plist(&[
            json!({"choiceIdentifier": "bing", "choiceAttribute": "selected", "attributeSetting": 0}),
        ]);
        assert!(plist.contains("<key>attributeSetting</key>\n\t\t<integer>0</integer>"));
        let fixture = fixture();
        let options = CaskOptions::default();
        let env = env(&fixture, &options);
        let (script, must_succeed, _) =
            script_command(&env, &json!({"executable": "Install.app/Contents/MacOS/Install", "args": ["--mode=silent"], "sudo": true, "must_succeed": false})).unwrap();
        assert!(!must_succeed);
        assert!(script.sudo);
        assert_eq!(
            script.program,
            env.staged
                .join("Install.app/Contents/MacOS/Install")
                .to_string_lossy()
        );
        assert_eq!(script.args, ["--mode=silent"]);
    }

    #[test]
    fn command_wrapper_script_text() {
        let text = command_wrapper_script(
            "/A/Firefox.app/Contents/MacOS/firefox",
            &["--new window".into()],
            &[("MOZ".into(), "1".into())],
        );
        assert_eq!(
            text,
            "#!/bin/bash\nMOZ=\"1\" exec \"/A/Firefox.app/Contents/MacOS/firefox\" '--new window' \"$@\"\n"
        );
    }

    #[test]
    fn guard_blocks_real_targets() {
        let fixture = fixture();
        let options = CaskOptions::default();
        let mut env = env(&fixture, &options);
        let real = CaskConfig::defaults(Path::new("/Users/nobody"));
        env.config = &real;
        std::fs::create_dir_all(env.staged.join("Demo.app")).unwrap();
        let app = artifact(json!([":app", ["Demo.app"]]), &fixture);
        let error = install(&env, &app).unwrap_err().to_string();
        assert!(error.contains("safety guard"), "{error}");
    }
}
