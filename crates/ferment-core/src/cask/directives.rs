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
use anyhow::{Result, bail};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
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
    let hosts = OnceCell::new();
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
            run_directive(env, directive, value, quit, &hosts)?;
        }
    }
    Ok(())
}

fn run_directive(
    env: &Env<'_>,
    directive: &str,
    value: &Value,
    quit: &mut Vec<String>,
    hosts: &OnceCell<Option<Hosts>>,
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
                if !dry_run {
                    if !app_running(&id) {
                        continue;
                    }
                    let console = std::fs::metadata("/dev/console")
                        .ok()
                        .map(|meta| meta.uid());
                    if !at_console(console, rustix::process::geteuid().as_raw()) {
                        ui::warn(&format!(
                            "Skipping quit of '{id}' outside the active GUI session."
                        ));
                        continue;
                    }
                    if !can_stop(hosts, &id, &[]) {
                        continue;
                    }
                }
                ui::ohai(&format!("Quitting application '{id}'..."));
                let result = system::run(&quit_command(&id), dry_run, false)?;
                if dry_run {
                    continue;
                }
                if !result.success
                    || !wait_for_exit(|| running_state(&id), std::time::Duration::from_secs(10))
                {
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
                if dry_run {
                    crate::ui::say(format_args!(
                        "Would send {signal} to the processes of application ID '{id}'"
                    ));
                    continue;
                }
                let pids = pids_for(&id)?;
                if pids.is_empty() || !can_stop(hosts, &id, &pids) {
                    continue;
                }
                let mut sent = false;
                for pid in pids {
                    if !owned_by_user(pid) {
                        ui::warn(&format!(
                            "Skipping signal to '{id}' because PID {pid} is not known to belong to the current user."
                        ));
                        continue;
                    }
                    ui::ohai(&format!("Signalling '{signal}' to application ID '{id}'"));
                    let command = SysCommand::new("/bin/kill", &["-s", &signal, &pid.to_string()]);
                    let result = system::run(&command, false, false)?;
                    if result.success {
                        sent = true;
                    } else {
                        ui::warn(&format!(
                            "Could not signal '{id}' (PID {pid}): {}",
                            result.stderr.trim()
                        ));
                    }
                }
                if sent {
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
                let listed = system::run(
                    &SysCommand::new("/usr/sbin/pkgutil", &[&format!("--pkgs={pattern}")]),
                    dry_run,
                    false,
                )?;
                for id in listed
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    crate::ui::say(format_args!("{id}"));
                    let info = system::run(
                        &SysCommand::new("/usr/sbin/pkgutil", &["--pkg-info-plist", id]),
                        false,
                        false,
                    )?;
                    let files = system::run(
                        &SysCommand::new("/usr/sbin/pkgutil", &["--files", id]),
                        false,
                        false,
                    )?;
                    let root = package_root(&info.stdout);
                    let entries: Vec<&str> = files
                        .stdout
                        .lines()
                        .filter(|line| !line.is_empty())
                        .collect();
                    for command in package_removal(id, &root, &entries, |path| {
                        path.is_dir() && !path.is_symlink()
                    }) {
                        system::run(&command, dry_run, false)?;
                    }
                }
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
    running_state(id) == Some(true)
}

fn running_state(id: &str) -> Option<bool> {
    let output = std::process::Command::new("/usr/bin/lsappinfo")
        .args(["find", &format!("bundleid={id}")])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| !output.stdout.trim_ascii().is_empty())
}

// Only a confirmed exit qualifies an app for reopening.
fn wait_for_exit(mut running: impl FnMut() -> Option<bool>, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match running() {
            Some(false) => return true,
            Some(true) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            _ => return false,
        }
    }
}

fn at_console(owner: Option<u32>, user: u32) -> bool {
    // The console belongs to root at the login window.
    user != 0 && owner == Some(user)
}

/// Follow parents through shell and login processes. Missing rows and
/// cycles mean we cannot establish that it is safe to stop an app.
fn ancestors(listing: &str, mut pid: u32) -> Option<Vec<u32>> {
    let parents: HashMap<u32, u32> = listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect();
    let mut pids = Vec::new();
    while pid > 1 {
        if pids.contains(&pid) {
            return None;
        }
        pids.push(pid);
        pid = *parents.get(&pid)?;
    }
    (pid == 1).then_some(pids)
}

struct Hosts {
    pids: Vec<u32>,
    bundles: Vec<String>,
}

impl Hosts {
    fn read() -> Option<Self> {
        let ps = system::run_checked(
            &SysCommand::new("/bin/ps", &["-axo", "pid=,ppid="]),
            false,
            false,
        )
        .ok()?;
        let pids = ancestors(&ps.stdout, std::process::id())?;
        // One Launch Services query for the whole chain. Processes without
        // an associated application produce no output.
        let mut info = SysCommand::new("/usr/bin/lsappinfo", &[]);
        for pid in &pids {
            info.args
                .extend(["info", "-only", "bundleid", "-app"].map(str::to_owned));
            info.args.push(pid.to_string());
        }
        let listing = system::run_checked(&info, false, false).ok()?;
        Self::from_listing(pids, &listing.stdout)
    }

    fn from_listing(pids: Vec<u32>, listing: &str) -> Option<Self> {
        // Even with -only, lsappinfo can emit an ASN header and other
        // fields for each application. Reject incomplete reports.
        let reports = listing
            .lines()
            .filter(|line| line.contains(" ASN:"))
            .count();
        let mut bundles = Vec::new();
        for line in listing
            .lines()
            .filter_map(|line| line.trim().strip_prefix("bundleID="))
        {
            let id = line.strip_prefix('"')?.strip_suffix('"')?;
            if id.is_empty() || id.contains('"') {
                return None;
            }
            bundles.push(id.to_owned());
        }
        if (!listing.trim().is_empty() && bundles.is_empty()) || reports > bundles.len() {
            return None;
        }
        Some(Self { pids, bundles })
    }

    fn contains(&self, id: &str, pids: &[u32]) -> bool {
        self.bundles
            .iter()
            .any(|host| host.eq_ignore_ascii_case(id))
            || pids.iter().any(|pid| self.pids.contains(pid))
    }
}

fn can_stop(hosts: &OnceCell<Option<Hosts>>, id: &str, pids: &[u32]) -> bool {
    let Some(hosts) = hosts.get_or_init(Hosts::read) else {
        ui::warn(&format!(
            "Skipping '{id}' because the host application could not be determined."
        ));
        return false;
    };
    if hosts.contains(id, pids) {
        ui::warn(&format!(
            "Skipping '{id}' because ferment is running inside it."
        ));
        return false;
    }
    true
}

/// Check the real UID immediately before each signal.
fn owned_by_user(pid: u32) -> bool {
    let owner = SysCommand::new("/bin/ps", &["-p", &pid.to_string(), "-o", "ruid="]);
    pid > 1
        && system::run_checked(&owner, false, false)
            .is_ok_and(|result| owner_matches(&result.stdout, rustix::process::getuid().as_raw()))
}

fn owner_matches(output: &str, user: u32) -> bool {
    output.trim().parse::<u32>() == Ok(user)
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
    let listed = system::run_checked(&SysCommand::new("/bin/launchctl", &["list"]), false, false)?;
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

/// `volume` + `install-location` from `pkgutil --pkg-info-plist`.
pub fn package_root(plist: &str) -> PathBuf {
    let value = |key: &str| -> Option<String> {
        let at = plist.find(&format!("<key>{key}</key>"))?;
        let rest = &plist[at..];
        let start = rest.find("<string>")? + 8;
        let end = rest[start..].find("</string>")? + start;
        Some(rest[start..end].to_owned())
    };
    let volume = value("volume").unwrap_or_else(|| "/".to_owned());
    let location = value("install-location").unwrap_or_default();
    Path::new(&volume).join(location.trim_start_matches('/'))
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
    fn only_reopen_after_confirmed_exit() {
        let timeout = std::time::Duration::ZERO;
        assert!(wait_for_exit(|| Some(false), timeout));
        assert!(!wait_for_exit(|| Some(true), timeout));
        assert!(!wait_for_exit(|| None, timeout));
    }

    #[test]
    fn hosts_cover_nested_apps_and_signal_targets() {
        let pids = ancestors("90 43\n 43   32\n32 9\n9 1\n99 1\n", 90).unwrap();
        assert_eq!(pids, [90, 43, 32, 9]);
        let listing = "[ NULL ]  ASN:0x0-0x1:\n  bundleID=\"org.example.Helper\" \n  bundle path=[ NULL ]\n\n\
            [ NULL ]  ASN:0x0-0x2:\n  bundleID=\"org.example.Host\"\n  executable path=[ NULL ]\n";
        let hosts = OnceCell::from(Hosts::from_listing(pids, listing));
        assert!(hosts.get().unwrap().is_some());
        assert!(!can_stop(&hosts, "org.example.host", &[]));
        assert!(!can_stop(&hosts, "org.example.Helper", &[99]));
        assert!(!can_stop(&hosts, "org.example.other", &[99, 32]));
        assert!(can_stop(&hosts, "org.example.HostExtra", &[99]));
    }

    #[test]
    fn unknown_processes_are_not_interrupted() {
        assert!(ancestors("90 43\n43 90", 90).is_none());
        assert!(ancestors("90 43", 90).is_none());
        assert!(ancestors("90 0", 90).is_none());
        assert!(Hosts::from_listing(vec![90], "").is_some()); // No GUI ancestors.
        assert!(Hosts::from_listing(vec![90], "unexpected output").is_none());
        assert!(Hosts::from_listing(vec![90], "bundleID=\"\"").is_none());
        assert!(
            Hosts::from_listing(
                vec![90],
                "A ASN:1\nbundleID=\"org.example.Helper\"\nB ASN:2"
            )
            .is_none()
        );
        assert!(!can_stop(&OnceCell::from(None), "org.example.App", &[]));
        assert!(at_console(Some(501), 501));
        assert!(!at_console(Some(501), 502));
        assert!(!at_console(Some(0), 0));
        assert!(!at_console(None, 501));
        assert!(owner_matches(" 501\n", 501));
        assert!(!owner_matches(" 502\n", 501));
        assert!(!owner_matches("", 501));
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
