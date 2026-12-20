//! `uninstall` and `zap` directives, in brew's `ORDERED_DIRECTIVES` order.
//!
//! Directives that act on the system (`launchctl`, `quit`, `signal`,
//! `login_item`, `kext`, `script`, `pkgutil`, root-owned `delete`) are built
//! as [`SysCommand`] lists and run through [`system::run`], which prints
//! instead of running with `--dry-run`. `trash`, `rmdir` and user-owned
//! `delete` work in-process.

use super::artifacts::{Env, script_command};
use super::record::Artifact;
use super::system::{self, SysCommand};
use crate::ui;
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const ORDER: [&str; 11] = [
    "early_script",
    "launchctl",
    "quit",
    "signal",
    "login_item",
    "kext",
    "script",
    "pkgutil",
    "delete",
    "trash",
    "rmdir",
];

/// Paths brew never deletes (`MacOS.undeletable?`).
const UNDELETABLE: &[&str] = &[
    "/",
    "/Applications",
    "/Library",
    "/Library/Application Support",
    "/Library/Caches",
    "/Library/Extensions",
    "/Library/Fonts",
    "/Library/Frameworks",
    "/Library/LaunchAgents",
    "/Library/LaunchDaemons",
    "/Library/Logs",
    "/Library/Preferences",
    "/Library/PreferencePanes",
    "/Library/PrivilegedHelperTools",
    "/Library/QuickLook",
    "/Library/Receipts",
    "/Library/Services",
    "/Library/StartupItems",
    "/System",
    "/Users",
    "/bin",
    "/etc",
    "/opt",
    "/private",
    "/private/etc",
    "/private/tmp",
    "/private/var",
    "/sbin",
    "/tmp",
    "/usr",
    "/usr/bin",
    "/usr/lib",
    "/usr/local",
    "/usr/local/bin",
    "/usr/local/lib",
    "/usr/local/share",
    "/usr/sbin",
    "/usr/share",
    "/var",
];

pub(super) fn undeletable(path: &Path, home: &Path) -> bool {
    UNDELETABLE.iter().any(|item| path == Path::new(item))
        || path == home
        || [
            "Library",
            "Library/Application Support",
            "Library/Caches",
            "Library/Preferences",
            "Applications",
            "Desktop",
            "Documents",
            "Downloads",
            ".config",
            ".local",
        ]
        .iter()
        .any(|item| path == home.join(item))
}

/// Which directives of a stanza wait for the last pass.
fn deferred(stanza: &str) -> &'static [&'static str] {
    if stanza == "zap" {
        &["pkgutil", "delete", "trash", "rmdir"]
    } else {
        &["rmdir"]
    }
}

fn items(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

fn strings(value: &Value) -> Vec<String> {
    items(value)
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// Run one pass of directives over `stanzas`: the immediate ones when
/// `deferred_pass` is false, the deferred ones when true. Bundle ids of
/// apps that were quit are added to `quit`.
pub fn dispatch(
    env: &Env<'_>,
    stanzas: &[&Artifact],
    deferred_pass: bool,
    quit: &mut Vec<String>,
) -> Result<()> {
    for directive in ORDER {
        for stanza in stanzas {
            if deferred(&stanza.key).contains(&directive) != deferred_pass {
                continue;
            }
            let Some(value) = stanza.kwargs.get(directive) else {
                continue;
            };
            let on_upgrade = strings(stanza.kwargs.get("on_upgrade").unwrap_or(&Value::Null));
            if env.upgrading
                && ((directive == "signal" && !on_upgrade.iter().any(|item| item == "signal"))
                    || directive == "login_item")
            {
                continue;
            }
            if directive == "quit" && env.options.no_quit {
                continue;
            }
            run_directive(env, directive, value, quit)?;
        }
    }
    Ok(())
}

fn run_directive(
    env: &Env<'_>,
    directive: &str,
    value: &Value,
    quit: &mut Vec<String>,
) -> Result<()> {
    let dry_run = env.options.dry_run;
    match directive {
        "early_script" | "script" => {
            for script in items(value) {
                run_script(env, &script)?;
            }
        }
        "launchctl" => {
            for label in strings(value) {
                for label in expand_launchctl_label(&label, dry_run)? {
                    ui::ohai(&format!("Removing launchctl service {label}"));
                    for sudo in [false, true] {
                        if sudo && !system::sudo_allowed() {
                            continue;
                        }
                        for command in launchctl_commands(&label, sudo, &env.home, dry_run)? {
                            system::run(&command, dry_run, false)?;
                        }
                    }
                }
            }
        }
        "quit" => {
            for id in strings(value) {
                if !dry_run && !app_running(&id) {
                    continue;
                }
                ui::ohai(&format!("Quitting application '{id}'..."));
                system::run(&quit_command(&id), dry_run, false)?;
                if dry_run {
                    continue;
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while app_running(&id) && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                if app_running(&id) {
                    ui::warn(&format!(
                        "Application '{id}' did not quit. Enable Automation access for \"Terminal → System Events\" in \"System Settings → Privacy & Security → Automation\" if you haven't already."
                    ));
                } else {
                    crate::ui::say(format_args!("Application '{id}' quit successfully."));
                    quit.push(id);
                }
            }
        }
        "signal" => {
            for (signal, id) in signal_pairs(value) {
                let pids = if dry_run { Vec::new() } else { pids_for(&id)? };
                if dry_run {
                    crate::ui::say(format_args!(
                        "Would send {signal} to the processes of application ID '{id}'"
                    ));
                }
                for pid in pids {
                    ui::ohai(&format!("Signalling '{signal}' to application ID '{id}'"));
                    system::run(
                        &SysCommand::new("/bin/kill", &["-s", &signal, &pid.to_string()]),
                        dry_run,
                        false,
                    )?;
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
            }
        }
        "login_item" => {
            for name in strings(value) {
                ui::ohai(&format!("Removing login item {name}"));
                system::run(&login_item_command(&name), dry_run, false)?;
            }
        }
        "kext" => {
            for id in strings(value) {
                ui::ohai(&format!("Unloading kernel extension {id}"));
                let loaded = system::run(
                    &SysCommand::new("/usr/sbin/kextstat", &["-l", "-b", &id]).sudo(true),
                    dry_run,
                    false,
                )?;
                if dry_run || !loaded.stdout.trim().is_empty() {
                    system::run(
                        &SysCommand::new("/sbin/kextunload", &["-b", &id]).sudo(true),
                        dry_run,
                        false,
                    )?;
                }
                let found = system::run(
                    &SysCommand::new("/usr/sbin/kextfind", &["-b", &id]).sudo(true),
                    dry_run,
                    false,
                )?;
                for path in found
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| line.starts_with('/'))
                {
                    ui::ohai(&format!("Removing kernel extension {path}"));
                    system::run(
                        &SysCommand::new("/bin/rm", &["-rf", path]).sudo(true),
                        dry_run,
                        false,
                    )?;
                }
            }
        }
        "pkgutil" => {
            ui::ohai("Uninstalling packages with `sudo` (which may request your password)...");
            for pattern in strings(value) {
                uninstall_packages(&pattern, |command| {
                    system::run_with_status(command, dry_run, false)
                })?;
            }
        }
        "delete" => {
            let paths = resolve_paths(env, value)?;
            if paths.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would remove files:"
            } else {
                "Removing files:"
            });
            for path in paths {
                crate::ui::say(format_args!("{}", path.display()));
                if undeletable(&path, &env.home) {
                    ui::warn(&format!(
                        "Skipping {}: it is a protected system location",
                        path.display()
                    ));
                    continue;
                }
                let parent = path.parent().unwrap_or(Path::new("/"));
                if dry_run {
                    continue;
                }
                if tempfile::tempfile_in(parent).is_err() {
                    system::run_checked(
                        &SysCommand::new("/bin/rm", &["-r", "-f", "--"])
                            .arg(path.to_string_lossy())
                            .sudo(true),
                        false,
                        false,
                    )?;
                } else {
                    super::guard(&path)?;
                    if path.is_dir() && !path.is_symlink() {
                        crate::install::make_writable_and_remove(&path)?;
                    } else {
                        std::fs::remove_file(&path)?;
                    }
                }
            }
        }
        "trash" => {
            let paths = resolve_paths(env, value)?;
            if paths.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would trash files:"
            } else {
                "Trashing files:"
            });
            let mut failed = Vec::new();
            for path in paths {
                crate::ui::say(format_args!("{}", path.display()));
                if undeletable(&path, &env.home) {
                    failed.push(path);
                    continue;
                }
                if !dry_run && trash(&path, &env.home).is_err() {
                    failed.push(path);
                }
            }
            if !failed.is_empty() {
                ui::warn("The following files could not be trashed, please do so manually:");
                for path in failed {
                    eprintln!("{}", path.display());
                }
            }
        }
        "rmdir" => {
            let dirs: Vec<PathBuf> = resolve_paths(env, value)?
                .into_iter()
                .filter(|dir| dir.is_dir() && !dir.is_symlink())
                .collect();
            if dirs.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would remove directories if empty:"
            } else {
                "Removing directories if empty:"
            });
            for dir in dirs {
                let shown = dir
                    .strip_prefix(&env.home)
                    .map(|rest| format!("~/{}", rest.display()))
                    .unwrap_or_else(|_| dir.display().to_string());
                crate::ui::say(format_args!("{shown}"));
                if !dry_run && !undeletable(&dir, &env.home) {
                    super::guard(&dir)?;
                    remove_if_empty(&dir);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn run_script(env: &Env<'_>, script: &Value) -> Result<()> {
    let (command, must_succeed, _) = script_command(env, script)?;
    ui::ohai(&format!("Running uninstall script {}", command.program));
    if command.program.contains('/') && !Path::new(&command.program).exists() {
        if env.options.force {
            ui::warn(&format!(
                "uninstall script {} does not exist; skipping.",
                command.program
            ));
            return Ok(());
        }
        bail!(
            "uninstall script {} does not exist. Run `fm uninstall --cask --force {}` to remove the cask without it",
            command.program,
            env.token
        );
    }
    if !env.options.run_scripts && !env.options.dry_run {
        ui::warn(&format!(
            "Skipping the uninstall script {}: FERMENT_CASK_NO_SCRIPTS is set",
            command.program
        ));
        return Ok(());
    }
    let ran = system::run(&command, env.options.dry_run, true)?;
    if must_succeed && !ran.success {
        bail!(
            "the uninstall script {} failed. Run it yourself to see why: {}",
            command.program,
            command.display()
        );
    }
    if !env.options.dry_run {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    Ok(())
}

/// Labels matching a `launchctl` wildcard, from `launchctl list`.
fn expand_launchctl_label(label: &str, dry_run: bool) -> Result<Vec<String>> {
    if !label.contains('*') || dry_run {
        return Ok(vec![label.to_owned()]);
    }
    let listed = system::run(&SysCommand::new("/bin/launchctl", &["list"]), false, false)?;
    let pattern: Vec<char> = label.chars().collect();
    Ok(listed
        .stdout
        .lines()
        .filter_map(|line| line.split('\t').nth(2))
        .filter(|name| {
            let name: Vec<char> = name.chars().collect();
            super::segment_matches(&pattern, &name)
        })
        .map(str::to_owned)
        .collect())
}

/// For one label and domain: look it up, remove it when present, and
/// delete its plist files. The lookup result decides whether `remove`
/// runs; in a dry run every command is listed.
pub fn launchctl_commands(
    label: &str,
    sudo: bool,
    home: &Path,
    dry_run: bool,
) -> Result<Vec<SysCommand>> {
    let check = SysCommand::new("/bin/launchctl", &["list", label]).sudo(sudo);
    let remove = SysCommand::new("/bin/launchctl", &["remove", label]).sudo(sudo);
    // Skip the root pass (and its password prompt) when there is no system
    // plist and launchd has no such system service, as brew does.
    if sudo && !dry_run {
        let has_plist = ["/Library/LaunchAgents", "/Library/LaunchDaemons"]
            .iter()
            .any(|dir| Path::new(dir).join(format!("{label}.plist")).exists());
        if !has_plist
            && !system::run(
                &SysCommand::new("/bin/launchctl", &["print", &format!("system/{label}")]),
                false,
                false,
            )?
            .success
        {
            return Ok(Vec::new());
        }
    }
    let found = dry_run || system::run(&check, false, false)?.success;
    let mut commands = if dry_run { vec![check] } else { Vec::new() };
    if found {
        commands.push(remove);
    }
    let dirs: Vec<PathBuf> = if sudo {
        vec![
            PathBuf::from("/Library/LaunchAgents"),
            PathBuf::from("/Library/LaunchDaemons"),
        ]
    } else {
        vec![
            home.join("Library/LaunchAgents"),
            home.join("Library/LaunchDaemons"),
        ]
    };
    for dir in dirs {
        let plist = dir.join(format!("{label}.plist"));
        if dry_run || plist.exists() {
            commands.push(
                SysCommand::new("/bin/rm", &["-f", "--"])
                    .arg(plist.to_string_lossy())
                    .sudo(sudo),
            );
        }
    }
    Ok(commands)
}

/// AppleScript that quits an app by bundle id.
pub fn quit_command(id: &str) -> SysCommand {
    SysCommand::new(
        "/usr/bin/osascript",
        &[
            "-e",
            &format!("tell application id \"{}\" to quit", id.replace('"', "")),
        ],
    )
}

pub fn login_item_command(name: &str) -> SysCommand {
    SysCommand::new(
        "/usr/bin/osascript",
        &[
            "-e",
            &format!(
                "tell application \"System Events\" to delete every login item whose name is \"{}\"",
                name.replace('"', "")
            ),
        ],
    )
}

/// Whether an app with this bundle id is running (read-only `lsappinfo`).
pub fn app_running(id: &str) -> bool {
    std::process::Command::new("/usr/bin/lsappinfo")
        .args(["find", &format!("bundleid={id}")])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| !String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

/// `signal:` values as `(signal, bundle id)` pairs; a flat list is paired up.
pub fn signal_pairs(value: &Value) -> Vec<(String, String)> {
    let list = items(value);
    if list.iter().all(Value::is_string) {
        return list
            .chunks(2)
            .filter_map(|pair| {
                Some((
                    pair.first()?.as_str()?.to_owned(),
                    pair.get(1)?.as_str()?.to_owned(),
                ))
            })
            .collect();
    }
    list.iter()
        .filter_map(|pair| {
            let pair = pair.as_array()?;
            Some((
                pair.first()?.as_str()?.to_owned(),
                pair.get(1)?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// PIDs of launchd jobs for a bundle id (`application.<id>.<n>` rows).
fn pids_for(id: &str) -> Result<Vec<u32>> {
    let listed = system::run(&SysCommand::new("/bin/launchctl", &["list"]), false, false)?;
    Ok(launchctl_pids(&listed.stdout, id))
}

pub fn launchctl_pids(listing: &str, id: &str) -> Vec<u32> {
    let pattern = regex::Regex::new(&format!(
        r"^(application\.)?{}(\.\d+){{0,2}}$",
        regex::escape(id)
    ))
    .expect("escaped pattern is valid");
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let pid = fields
                .next()?
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid != 0)?;
            let label = fields.nth(1)?.trim();
            pattern.is_match(label).then_some(pid)
        })
        .collect()
}

/// Stop on the first failed command. In particular, never forget the
/// receipt for a package whose files could not be removed.
fn uninstall_packages(
    pattern: &str,
    mut run: impl FnMut(&SysCommand) -> Result<(system::Ran, Option<i32>)>,
) -> Result<()> {
    let list = SysCommand::new("/usr/sbin/pkgutil", &[&format!("--pkgs={pattern}")]);
    let (listed, code) = run(&list)?;
    // pkgutil exits 1 without output when nothing matches.
    if code == Some(1) && listed.stdout.is_empty() && listed.stderr.is_empty() {
        return Ok(());
    }
    for id in listed
        .checked(&list)?
        .stdout
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        ui::say(format_args!("{id}"));
        let mut query = |flag: &str| -> Result<String> {
            let command = SysCommand::new("/usr/sbin/pkgutil", &[flag, id]);
            let (result, _) = run(&command)?;
            Ok(result.checked(&command)?.stdout)
        };
        let root = checked_package_root(&query("--pkg-info-plist")?)
            .with_context(|| format!("invalid package receipt for {id}"))?;
        let files = query("--files")?;
        let entries: Vec<_> = files.lines().filter(|line| !line.is_empty()).collect();
        for entry in &entries {
            super::inside(&root, entry)?;
        }
        let commands = package_removal(id, &root, &entries, |path| {
            path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        });
        for command in commands {
            let (result, code) = run(&command)?;
            if code == Some(1) && shared_directories(&command, &result.stderr) {
                continue;
            }
            result.checked(&command)?;
        }
    }
    Ok(())
}

// rmdir may leave shared directories in place. A sudo failure can return
// the same status, so require both rmdir diagnostics and the expected state.
fn shared_directories(command: &SysCommand, stderr: &str) -> bool {
    command.program == "/bin/rmdir"
        && !stderr.is_empty()
        && stderr.lines().all(|line| line.starts_with("rmdir:"))
        && command.args[1..]
            .iter()
            .all(|path| match std::fs::read_dir(path) {
                Ok(mut entries) => matches!(entries.next(), Some(Ok(_))),
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            })
}

/// `volume` + `install-location` from `pkgutil --pkg-info-plist`, or an
/// empty path for an invalid receipt.
pub fn package_root(plist: &str) -> PathBuf {
    checked_package_root(plist).unwrap_or_default()
}

fn checked_package_root(plist: &str) -> Result<PathBuf> {
    let volume = crate::services::plist_string(plist, "volume").context("missing volume")?;
    let location = crate::services::plist_string(plist, "install-location")
        .context("missing install-location")?;
    let volume = Path::new(&volume);
    if !volume.is_absolute()
        || volume
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        bail!("invalid package volume {}", volume.display());
    }
    super::inside(volume, location.trim_start_matches('/'))
}

/// Commands that remove a package's files (files first, then directories
/// deepest first) and forget its receipt.
pub fn package_removal(
    id: &str,
    root: &Path,
    entries: &[&str],
    is_dir: impl Fn(&Path) -> bool,
) -> Vec<SysCommand> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries {
        let path = root.join(entry);
        if UNDELETABLE.iter().any(|item| path == Path::new(item)) {
            continue;
        }
        if is_dir(&path) {
            dirs.push(path)
        } else {
            files.push(path)
        }
    }
    let mut commands = Vec::new();
    for chunk in files.chunks(256) {
        let mut command = SysCommand::new("/bin/rm", &["-f", "--"]).sudo(true);
        command
            .args
            .extend(chunk.iter().map(|path| path.to_string_lossy().into_owned()));
        commands.push(command);
    }
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for chunk in dirs.chunks(256) {
        let mut command = SysCommand::new("/bin/rmdir", &["--"]).sudo(true);
        command
            .args
            .extend(chunk.iter().map(|path| path.to_string_lossy().into_owned()));
        commands.push(command);
    }
    commands.push(SysCommand::new("/usr/sbin/pkgutil", &["--forget", id]).sudo(true));
    commands
}

/// Expand `~` from `HOME`, refuse relative paths and `..`, then glob.
pub fn resolve_paths(env: &Env<'_>, value: &Value) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for text in strings(value) {
        let path = super::record::expand_tilde(&text, &env.home);
        if !path.is_absolute() {
            bail!(
                "the cask names the relative path `{text}` for removal; only absolute or `~` paths are allowed. Report the cask"
            );
        }
        if path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            bail!(
                "the cask names the path `{text}` with `..` for removal, which is not allowed. Report the cask"
            );
        }
        out.extend(super::glob(&path.to_string_lossy()));
    }
    Ok(out)
}

/// Move a path into `~/.Trash`, renaming on a clash.
fn trash(path: &Path, home: &Path) -> Result<()> {
    super::guard(path)?;
    let bin = home.join(".Trash");
    std::fs::create_dir_all(&bin)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_owned());
    let mut target = bin.join(&name);
    let mut counter = 1;
    while target.symlink_metadata().is_ok() {
        target = bin.join(format!("{name} {counter}"));
        counter += 1;
    }
    std::fs::rename(path, &target)?;
    Ok(())
}

/// Remove `.DS_Store` files and directories that hold only directories.
fn remove_if_empty(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name() == ".DS_Store" {
            let _ = std::fs::remove_file(&path);
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            empty &= remove_if_empty(&path);
        } else {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn system_command_builders() {
        assert_eq!(
            quit_command("org.mozilla.firefox").display(),
            "/usr/bin/osascript -e 'tell application id \"org.mozilla.firefox\" to quit'"
        );
        assert_eq!(
            login_item_command("AlDente").display(),
            "/usr/bin/osascript -e 'tell application \"System Events\" to delete every login item whose name is \"AlDente\"'"
        );
        let commands = launchctl_commands("com.x.helper", true, Path::new("/H"), true).unwrap();
        let shown: Vec<String> = commands.iter().map(SysCommand::display).collect();
        assert_eq!(
            shown,
            [
                "/usr/bin/sudo -u root -E -- /bin/launchctl list com.x.helper",
                "/usr/bin/sudo -u root -E -- /bin/launchctl remove com.x.helper",
                "/usr/bin/sudo -u root -E -- /bin/rm -f -- /Library/LaunchAgents/com.x.helper.plist",
                "/usr/bin/sudo -u root -E -- /bin/rm -f -- /Library/LaunchDaemons/com.x.helper.plist",
            ]
        );
        let user = launchctl_commands("com.x.helper", false, Path::new("/H"), true).unwrap();
        assert_eq!(
            user[2].display(),
            "/bin/rm -f -- /H/Library/LaunchAgents/com.x.helper.plist"
        );
    }

    #[test]
    fn signals_and_pids() {
        assert_eq!(
            signal_pairs(&json!(["QUIT", "com.adobe.accmac"])),
            [("QUIT".to_owned(), "com.adobe.accmac".to_owned())]
        );
        assert_eq!(
            signal_pairs(&json!([["TERM", "a"], ["KILL", "a"]])).len(),
            2
        );
        let listing = "PID\tStatus\tLabel\n123\t0\tapplication.com.x.app.12345.67890\n-\t0\tcom.x.app\n456\t0\tcom.x.app\n789\t0\tcom.x.application2\n";
        assert_eq!(launchctl_pids(listing, "com.x.app"), [123, 456]);
    }

    #[test]
    fn package_removal_order() {
        let plist = "<plist><dict><key>install-location</key><string>Applications</string><key>volume</key><string>/</string></dict></plist>";
        let root = package_root(plist);
        assert_eq!(root, Path::new("/Applications"));
        let entries = ["X.app", "X.app/Contents", "X.app/Contents/Info.plist"];
        let commands = package_removal("com.x.pkg", &root, &entries, |path| {
            !path.to_string_lossy().ends_with(".plist")
        });
        let shown: Vec<String> = commands.iter().map(SysCommand::display).collect();
        assert_eq!(
            shown,
            [
                "/usr/bin/sudo -u root -E -- /bin/rm -f -- /Applications/X.app/Contents/Info.plist",
                "/usr/bin/sudo -u root -E -- /bin/rmdir -- /Applications/X.app/Contents /Applications/X.app",
                "/usr/bin/sudo -u root -E -- /usr/sbin/pkgutil --forget com.x.pkg",
            ]
        );
    }

    fn command_output(code: i32, stdout: &str, stderr: &str) -> (system::Ran, Option<i32>) {
        let ran = system::Ran {
            success: code == 0,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        (ran, Some(code))
    }

    #[test]
    fn package_removal_stops_at_the_first_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Tools & Extras");
        std::fs::create_dir(&root).unwrap();
        let info = format!(
            "<dict><key>volume</key>\n\t<string>{}</string>\n\
             <key>install-location</key>\n\t<string>Tools &amp; Extras</string></dict>",
            dir.path().display()
        );
        let steps = [
            ("--pkgs=example", "org.example.pkg\n"),
            ("--pkg-info-plist", info.as_str()),
            ("--files", "App Data\tFile\n.\n"),
            ("-f", ""),
            ("--", ""),
            ("--forget", ""),
        ];
        let simulate = |fail_at: usize, diagnostic: &str| {
            let mut count = 0;
            let result = uninstall_packages("example", |command| {
                let (arg, stdout) = steps[count];
                assert_eq!(command.args[0], arg);
                if command.program == "/bin/rm" {
                    assert_eq!(Path::new(&command.args[2]), root.join("App Data\tFile"));
                }
                let result = if count == fail_at {
                    command_output(1, stdout, diagnostic)
                } else {
                    command_output(0, stdout, "")
                };
                count += 1;
                Ok(result)
            });
            (result, count)
        };
        for failure in 0..steps.len() {
            let (result, count) = simulate(failure, "test failure");
            assert!(result.unwrap_err().to_string().contains("test failure"));
            assert_eq!(count, failure + 1);
        }
        // A failed rmdir is expected for a shared, non-empty directory.
        std::fs::write(root.join("unrelated"), b"").unwrap();
        let (result, count) = simulate(4, "rmdir: shared: Directory not empty");
        result.unwrap();
        assert_eq!(count, steps.len());
        for diagnostic in [
            "",
            "sudo: authorization failed",
            "rmdir: shared\nsudo: failed",
        ] {
            let (result, count) = simulate(4, diagnostic);
            assert!(result.is_err());
            assert_eq!(count, 5);
        }
    }

    #[test]
    fn package_lookup_distinguishes_no_matches_from_errors() {
        for code in [Some(1), Some(2), None] {
            let result = uninstall_packages("example", |_| Ok((system::Ran::default(), code)));
            assert_eq!(result.is_ok(), code == Some(1));
        }
    }

    #[test]
    fn package_dry_run_and_interrupted_batch() {
        let mut calls = 0;
        uninstall_packages("example", |command| {
            calls += 1;
            system::run_with_status(command, true, false)
        })
        .unwrap();
        assert_eq!(calls, 1);

        let mut queried = Vec::new();
        let result = uninstall_packages("example", |command| {
            let stdout = match command.args[0].as_str() {
                "--pkgs=example" => "org.example.first\norg.example.second",
                "--pkg-info-plist" => {
                    queried.push(command.args[1].clone());
                    "<key>volume</key><string>/</string><key>install-location</key><string>/</string>"
                }
                "--files" => "Library/Example/file",
                "-f" => bail!("authorization unavailable"),
                other => panic!("unexpected operation {other}"),
            };
            Ok(command_output(0, stdout, ""))
        });
        assert_eq!(result.unwrap_err().to_string(), "authorization unavailable");
        assert_eq!(queried, ["org.example.first"]);
    }

    #[test]
    fn invalid_package_paths_abort_before_any_removal() {
        let info =
            "<key>volume</key><string>/</string><key>install-location</key><string>Apps</string>";
        for (plist, files) in [
            ("", "item"),
            ("<key>volume</key><string>/</string>", "item"),
            (info, "item\n../other"),
            (info, "/other"),
        ] {
            let result = uninstall_packages("example", |command| {
                assert!(!command.sudo);
                let stdout = match command.args[0].as_str() {
                    "--pkgs=example" => "org.example.pkg",
                    "--pkg-info-plist" => plist,
                    "--files" => files,
                    arg => panic!("unexpected command argument {arg}"),
                };
                Ok(command_output(0, stdout, ""))
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn trash_and_rmdir_stay_in_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".config/op")).unwrap();
        std::fs::write(home.join(".config/op/config"), b"x").unwrap();
        trash(&home.join(".config/op"), &home).unwrap();
        assert!(home.join(".Trash/op/config").is_file());
        std::fs::create_dir_all(home.join(".config/op")).unwrap();
        trash(&home.join(".config/op"), &home).unwrap();
        assert!(home.join(".Trash/op 1").is_dir());
        std::fs::create_dir_all(home.join("a/b/c")).unwrap();
        std::fs::write(home.join("a/b/.DS_Store"), b"").unwrap();
        assert!(remove_if_empty(&home.join("a")));
        assert!(!home.join("a").exists());
        assert!(undeletable(&home.join("Library"), &home));
        assert!(trash(Path::new("/Users/nobody/x"), Path::new("/Users/nobody")).is_err());
    }
}
