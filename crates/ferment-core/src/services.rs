//! Background services: launchd property lists and systemd units generated
//! from a formula's `service` block, and the state of those services.
//!
//! The text written matches brew's `Homebrew::Service#to_plist`,
//! `#to_systemd_unit` and `#to_systemd_timer` byte for byte, and the file
//! names (`sh.brew.<name>`, legacy `homebrew.mxcl.<name>` / `homebrew.<name>`)
//! are brew's, so `brew services` and `fm services` see and control the same
//! services.
//!
//! Every call that changes the service manager's state goes through
//! [`System::change`]. With `FERMENT_SERVICES_DRY_RUN=1` it prints the command
//! instead of running it.

use crate::api::{FormulaRecord, expand_placeholders};
use crate::config::{Config, Os, Paths};
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The service manager of the running system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Launchd,
    Systemd,
}

impl Manager {
    /// `.plist` for launchd, `.service` for systemd.
    pub fn extension(self) -> &'static str {
        match self {
            Manager::Launchd => ".plist",
            Manager::Systemd => ".service",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunType {
    Immediate,
    Interval,
    Cron,
}

/// The `keep_alive` hash: `{always:}`, `{successful_exit:}`, `{crashed:}` or `{path:}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepAlive {
    pub present: bool,
    pub always: Option<bool>,
    pub successful_exit: Option<bool>,
    pub crashed: Option<bool>,
    pub path: Option<String>,
}

/// A parsed cron statement; `None` is `*`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cron {
    pub minute: Option<i64>,
    pub hour: Option<i64>,
    pub day: Option<i64>,
    pub month: Option<i64>,
    pub weekday: Option<i64>,
}

impl Cron {
    /// brew's `parse_cron`: `@hourly` and friends, or five fields where
    /// each is `*` or an integer.
    pub fn parse(text: &str) -> Option<Cron> {
        let mut cron = Cron::default();
        match text {
            "@hourly" => cron.minute = Some(0),
            "@daily" => (cron.minute, cron.hour) = (Some(0), Some(0)),
            "@weekly" => (cron.minute, cron.hour, cron.weekday) = (Some(0), Some(0), Some(0)),
            "@monthly" => (cron.minute, cron.hour, cron.day) = (Some(0), Some(0), Some(1)),
            "@yearly" | "@annually" => {
                (cron.minute, cron.hour, cron.day, cron.month) =
                    (Some(0), Some(0), Some(1), Some(1));
            }
            _ => {
                let parts: Vec<&str> = text.split_whitespace().collect();
                if parts.len() != 5 {
                    return None;
                }
                let mut values = [None; 5];
                for (slot, part) in values.iter_mut().zip(&parts) {
                    if *part != "*" {
                        *slot = Some(part.parse().ok()?);
                    }
                }
                [cron.minute, cron.hour, cron.day, cron.month, cron.weekday] = values;
            }
        }
        Some(cron)
    }

    /// Ruby's insertion order of the parsed hash: Month, Day, Weekday, Hour, Minute.
    fn entries(&self) -> [(&'static str, Option<i64>); 5] {
        [
            ("Month", self.month),
            ("Day", self.day),
            ("Weekday", self.weekday),
            ("Hour", self.hour),
            ("Minute", self.minute),
        ]
    }

    /// The cron statement again: `25 6 * * *`.
    pub fn statement(&self) -> String {
        [self.minute, self.hour, self.day, self.month, self.weekday]
            .iter()
            .map(|value| value.map_or_else(|| "*".to_owned(), |v| v.to_string()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The hash as JSON, in Ruby's key order (`brew services info --json`).
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        for (key, value) in self.entries() {
            map.insert(
                key.to_owned(),
                value.map_or_else(|| Value::from("*"), Value::from),
            );
        }
        Value::Object(map)
    }

    /// Ruby's `Hash#inspect`: `{Month: "*", Day: "*", Weekday: "*", Hour: 6, Minute: 25}`.
    pub fn inspect(&self) -> String {
        let fields: Vec<String> = self
            .entries()
            .iter()
            .map(|(key, value)| match value {
                Some(value) => format!("{key}: {value}"),
                None => format!("{key}: \"*\""),
            })
            .collect();
        format!("{{{}}}", fields.join(", "))
    }
}

/// A listening socket: `tcp://127.0.0.1:6667`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Socket {
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: String,
}

/// A formula's `service do ... end` block, rebuilt from the API record's
/// `service_args`, `service_run_args`, `service_run_kwargs` and
/// `service_name_args`, with path placeholders expanded and the user's
/// `services/<formula>.env` overrides applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    pub formula: String,
    pub plist_name: String,
    pub plist_name_explicit: bool,
    pub service_name: String,
    pub service_name_explicit: bool,
    /// The program and its arguments; empty when the block only names a
    /// service whose file the formula installs itself.
    pub run: Vec<String>,
    pub run_type: RunType,
    pub interval: Option<i64>,
    pub cron: Option<Cron>,
    pub keep_alive: KeepAlive,
    pub launch_only_once: bool,
    pub require_root: bool,
    pub run_at_load: bool,
    /// Effective environment, in insertion order (`.env` overrides applied).
    pub environment: Vec<(String, String)>,
    pub working_dir: Option<String>,
    pub root_dir: Option<String>,
    pub input_path: Option<String>,
    pub log_path: Option<String>,
    pub error_log_path: Option<String>,
    pub restart_delay: Option<i64>,
    pub throttle_interval: Option<i64>,
    pub stop_timeout: Option<i64>,
    pub nice: Option<i64>,
    pub process_type: Option<String>,
    pub macos_legacy_timers: bool,
    pub sockets: Vec<Socket>,
    home: PathBuf,
}

/// Where a service spec is read: the platform, prefix and the user's home
/// and config directory (for `services/<formula>.env`).
pub struct SpecContext<'a> {
    pub os: Os,
    pub paths: &'a Paths,
    pub home: &'a Path,
    pub user_config_home: &'a Path,
    pub root: bool,
}

/// A symbol in the API (`":immediate"`) without its colon.
fn symbol(value: &Value) -> Option<&str> {
    value.as_str().map(|text| text.trim_start_matches(':'))
}

/// Integers may arrive as JSON numbers or numeric strings.
fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

impl ServiceSpec {
    /// Build the spec from an API record. `None` when the formula has no
    /// `service` block.
    pub fn from_record(
        name: &str,
        record: &FormulaRecord,
        cx: &SpecContext<'_>,
    ) -> Option<ServiceSpec> {
        let present = |value: &Option<Value>| match value {
            None | Some(Value::Null) => false,
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::Object(map)) => !map.is_empty(),
            Some(_) => true,
        };
        if !present(&record.service_args)
            && !present(&record.service_run_args)
            && !present(&record.service_run_kwargs)
            && !present(&record.service_name_args)
        {
            return None;
        }
        let expand = |text: &str| expand_placeholders(text, cx.paths);
        let canonical = format!("sh.brew.{name}");
        let mut spec = ServiceSpec {
            formula: name.to_owned(),
            plist_name: canonical.clone(),
            plist_name_explicit: false,
            service_name: canonical,
            service_name_explicit: false,
            run: Vec::new(),
            run_type: RunType::Immediate,
            interval: None,
            cron: None,
            keep_alive: KeepAlive::default(),
            launch_only_once: false,
            require_root: false,
            run_at_load: true,
            environment: Vec::new(),
            working_dir: None,
            root_dir: None,
            input_path: None,
            log_path: None,
            error_log_path: None,
            restart_delay: None,
            throttle_interval: None,
            stop_timeout: None,
            nice: None,
            process_type: None,
            macos_legacy_timers: false,
            sockets: Vec::new(),
            home: cx.home.to_path_buf(),
        };
        if let Some(Value::Object(names)) = &record.service_name_args {
            if let Some(label) = names.get(":macos").and_then(Value::as_str) {
                spec.plist_name = label.to_owned();
                spec.plist_name_explicit = true;
            }
            if let Some(unit) = names.get(":linux").and_then(Value::as_str) {
                spec.service_name = unit.to_owned();
                spec.service_name_explicit = true;
            }
        }
        // `run(*service_run_args, **service_run_kwargs)`.
        let os_key = match cx.os {
            Os::Macos => ":macos",
            Os::Linux => ":linux",
        };
        let command = match &record.service_run_args {
            Some(Value::Array(args)) if !args.is_empty() => args.first(),
            _ => match &record.service_run_kwargs {
                Some(Value::Object(kwargs)) => kwargs.get(os_key),
                _ => None,
            },
        };
        spec.run = match command {
            Some(Value::String(program)) => vec![expand(program)],
            Some(Value::Array(argv)) => argv
                .iter()
                .map(|arg| match arg {
                    Value::String(text) => expand(text),
                    other => other.to_string(),
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut environment = Vec::new();
        for pair in record
            .service_args
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(key), Some(value)) = (pair.get(0).and_then(symbol), pair.get(1)) else {
                continue;
            };
            let path = || value.as_str().map(expand);
            match key {
                "run_type" => {
                    spec.run_type = match symbol(value) {
                        Some("interval") => RunType::Interval,
                        Some("cron") => RunType::Cron,
                        _ => RunType::Immediate,
                    }
                }
                "interval" => spec.interval = integer(value),
                "cron" => spec.cron = value.as_str().and_then(Cron::parse),
                "keep_alive" => {
                    spec.keep_alive = match value {
                        Value::Bool(always) => KeepAlive {
                            present: true,
                            always: Some(*always),
                            ..KeepAlive::default()
                        },
                        Value::Object(map) => KeepAlive {
                            present: !map.is_empty(),
                            always: map.get(":always").and_then(Value::as_bool),
                            successful_exit: map.get(":successful_exit").and_then(Value::as_bool),
                            crashed: map.get(":crashed").and_then(Value::as_bool),
                            path: map.get(":path").and_then(Value::as_str).map(expand),
                        },
                        _ => KeepAlive::default(),
                    }
                }
                "launch_only_once" => spec.launch_only_once = value.as_bool() == Some(true),
                "require_root" => spec.require_root = value.as_bool() == Some(true),
                "run_at_load" => spec.run_at_load = value.as_bool() != Some(false),
                "environment_variables" => {
                    for (name, value) in value.as_object().into_iter().flatten() {
                        let text = match value {
                            Value::String(text) => expand(text),
                            other => other.to_string(),
                        };
                        environment.push((name.trim_start_matches(':').to_owned(), text));
                    }
                }
                "working_dir" => spec.working_dir = path(),
                "root_dir" => spec.root_dir = path(),
                "input_path" => spec.input_path = path(),
                "log_path" => spec.log_path = path(),
                "error_log_path" => spec.error_log_path = path(),
                "restart_delay" => spec.restart_delay = integer(value),
                "throttle_interval" => spec.throttle_interval = integer(value),
                "stop_timeout" => spec.stop_timeout = integer(value),
                "nice" => spec.nice = integer(value),
                "process_type" => spec.process_type = symbol(value).map(str::to_owned),
                "macos_legacy_timers" => spec.macos_legacy_timers = value.as_bool() == Some(true),
                "sockets" => {
                    let entries: Vec<(String, &str)> = match value {
                        Value::String(text) => vec![("listeners".to_owned(), text.as_str())],
                        Value::Object(map) => map
                            .iter()
                            .filter_map(|(name, socket)| {
                                Some((name.trim_start_matches(':').to_owned(), socket.as_str()?))
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    spec.sockets = entries
                        .into_iter()
                        .filter_map(|(name, text)| {
                            let (kind, rest) = text.split_once("://")?;
                            let (host, port) = rest.rsplit_once(':')?;
                            let valid = !kind.is_empty()
                                && kind.bytes().all(|b| b.is_ascii_alphabetic())
                                && !host.is_empty()
                                && !port.is_empty()
                                && port.bytes().all(|b| b.is_ascii_digit());
                            valid.then(|| Socket {
                                name,
                                kind: kind.to_owned(),
                                host: host.to_owned(),
                                port: port.to_owned(),
                            })
                        })
                        .collect();
                }
                _ => {}
            }
        }
        spec.environment = effective_environment(environment, name, cx);
        Some(spec)
    }

    /// Whether a run command exists, so files can be generated.
    pub fn has_command(&self) -> bool {
        !self.run.is_empty()
    }

    pub fn timed(&self) -> bool {
        matches!(self.run_type, RunType::Cron | RunType::Interval)
    }

    /// brew's `keep_alive?`: set, and not `always: false`.
    pub fn keeps_alive(&self) -> bool {
        self.keep_alive.present && self.keep_alive.always != Some(false)
    }

    /// `File.expand_path` for `~` and `~/...`.
    fn expand_home(&self, path: &str) -> String {
        if path == "~" {
            return self.home.to_string_lossy().into_owned();
        }
        match path.strip_prefix("~/") {
            Some(rest) => self.home.join(rest).to_string_lossy().into_owned(),
            None => path.to_owned(),
        }
    }

    /// The run command with `~` expanded.
    pub fn command(&self) -> Vec<String> {
        self.run.iter().map(|arg| self.expand_home(arg)).collect()
    }

    /// Directories `services start` creates before loading the service.
    pub fn path_dirs(&self) -> Vec<PathBuf> {
        let dir = |path: &Option<String>| {
            let path = path
                .as_deref()
                .filter(|path| path.starts_with(['/', '~']))?;
            Some(PathBuf::from(self.expand_home(path)))
        };
        let mut dirs: Vec<PathBuf> = [dir(&self.working_dir), dir(&self.root_dir)]
            .into_iter()
            .flatten()
            .collect();
        for path in [&self.input_path, &self.log_path, &self.error_log_path] {
            if let Some(parent) = dir(path).and_then(|path| path.parent().map(Path::to_path_buf)) {
                dirs.push(parent);
            }
        }
        let mut seen = Vec::with_capacity(dirs.len());
        for dir in dirs {
            if !seen.contains(&dir) {
                seen.push(dir);
            }
        }
        seen
    }

    /// The command line shown by `services info`: `KEY="value" quoted args`.
    pub fn manual_command(&self) -> String {
        let mut parts: Vec<String> = self
            .environment
            .iter()
            .filter(|(key, _)| key != "PATH")
            .map(|(key, value)| format!("{key}=\"{value}\""))
            .collect();
        parts.extend(self.command().iter().map(|arg| sh_quote(arg)));
        parts.join(" ")
    }

    /// The launchd property list, as brew's `to_plist` writes it.
    pub fn to_plist(&self) -> String {
        let string = |text: &str| Plist::String(text.to_owned());
        let integer = Plist::Integer;
        let mut dict: Vec<(String, Plist)> = vec![
            ("Label".into(), string(&self.plist_name)),
            (
                "ProgramArguments".into(),
                Plist::Array(self.command().iter().map(|arg| string(arg)).collect()),
            ),
            ("RunAtLoad".into(), Plist::Bool(self.run_at_load)),
        ];
        let mut put = |key: &str, value: Plist| dict.push((key.to_owned(), value));
        if self.launch_only_once {
            put("LaunchOnlyOnce", Plist::Bool(true));
        }
        if self.macos_legacy_timers {
            put("LegacyTimers", Plist::Bool(true));
        }
        if let Some(value) = self.stop_timeout {
            put("ExitTimeOut", integer(value));
        }
        if let Some(value) = self.restart_delay {
            put("TimeOut", integer(value));
        }
        if let Some(value) = self.throttle_interval {
            put("ThrottleInterval", integer(value));
        }
        if let Some(kind) = &self.process_type {
            let mut chars = kind.chars();
            let capitalized: String = chars
                .next()
                .map(|first| {
                    first
                        .to_uppercase()
                        .chain(chars.flat_map(char::to_lowercase))
                        .collect()
                })
                .unwrap_or_default();
            put("ProcessType", Plist::String(capitalized));
        }
        if let Some(value) = self.nice {
            put("Nice", integer(value));
        }
        if let (Some(value), RunType::Interval) = (self.interval, self.run_type) {
            put("StartInterval", integer(value));
        }
        for (key, value) in [
            ("WorkingDirectory", &self.working_dir),
            ("RootDirectory", &self.root_dir),
            ("StandardInPath", &self.input_path),
            ("StandardOutPath", &self.log_path),
            ("StandardErrorPath", &self.error_log_path),
        ] {
            if let Some(path) = value.as_deref().filter(|path| !path.is_empty()) {
                put(key, Plist::String(self.expand_home(path)));
            }
        }
        if !self.environment.is_empty() {
            put(
                "EnvironmentVariables",
                Plist::Dict(
                    self.environment
                        .iter()
                        .map(|(key, value)| (key.clone(), Plist::String(value.clone())))
                        .collect(),
                ),
            );
        }
        if self.keeps_alive() {
            let keep = &self.keep_alive;
            let value = if keep.always == Some(true) {
                Some(Plist::Bool(true))
            } else if let Some(value) = keep.successful_exit {
                Some(Plist::Dict(vec![(
                    "SuccessfulExit".into(),
                    Plist::Bool(value),
                )]))
            } else if let Some(value) = keep.crashed {
                Some(Plist::Dict(vec![("Crashed".into(), Plist::Bool(value))]))
            } else {
                keep.path
                    .as_ref()
                    .filter(|path| !path.is_empty())
                    .map(|path| {
                        Plist::Dict(vec![("PathState".into(), Plist::String(path.clone()))])
                    })
            };
            if let Some(value) = value {
                put("KeepAlive", value);
            }
        }
        if !self.sockets.is_empty() {
            let sockets = self
                .sockets
                .iter()
                .map(|socket| {
                    (
                        socket.name.clone(),
                        Plist::Dict(vec![
                            ("SockNodeName".into(), Plist::String(socket.host.clone())),
                            ("SockServiceName".into(), Plist::String(socket.port.clone())),
                            (
                                "SockProtocol".into(),
                                Plist::String(socket.kind.to_uppercase()),
                            ),
                        ]),
                    )
                })
                .collect();
            put("Sockets", Plist::Dict(sockets));
        }
        if let (Some(cron), RunType::Cron) = (self.cron, self.run_type) {
            let entries = cron
                .entries()
                .iter()
                .filter_map(|(key, value)| Some(((*key).to_owned(), Plist::Integer((*value)?))))
                .collect();
            put("StartCalendarInterval", Plist::Dict(entries));
        }
        put(
            "LimitLoadToSessionType",
            Plist::Array(
                ["Aqua", "Background", "LoginWindow", "StandardIO", "System"]
                    .iter()
                    .map(|kind| string(kind))
                    .collect(),
            ),
        );
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n",
        );
        Plist::Dict(dict).write(0, &mut out);
        out.push_str("</plist>\n");
        out
    }

    /// The systemd unit, as brew's `to_systemd_unit` writes it.
    pub fn to_systemd_unit(&self) -> String {
        let command: Vec<String> = self
            .command()
            .iter()
            .map(|arg| systemd_quote(arg))
            .collect();
        let mut options = vec![
            format!(
                "Type={}",
                if self.launch_only_once {
                    "oneshot"
                } else {
                    "simple"
                }
            ),
            format!("ExecStart={}", command.join(" ")),
        ];
        let keep = &self.keep_alive;
        if keep.present {
            if keep.always == Some(true) || keep.crashed == Some(true) {
                options.push("Restart=on-failure".into());
            } else if let Some(success) = keep.successful_exit {
                options.push(format!(
                    "Restart={}",
                    if success { "on-success" } else { "on-failure" }
                ));
            }
        }
        if let Some(value) = self.restart_delay {
            options.push(format!("RestartSec={value}"));
        }
        if let Some(value) = self.stop_timeout {
            options.push(format!("TimeoutStopSec={value}"));
        }
        if let Some(value) = self.nice {
            options.push(format!("Nice={value}"));
        }
        for (key, value) in [
            ("WorkingDirectory=", &self.working_dir),
            ("RootDirectory=", &self.root_dir),
            ("StandardInput=file:", &self.input_path),
            ("StandardOutput=append:", &self.log_path),
            ("StandardError=append:", &self.error_log_path),
        ] {
            if let Some(path) = value.as_deref().filter(|path| !path.is_empty()) {
                options.push(format!("{key}{}", self.expand_home(path)));
            }
        }
        for (key, value) in &self.environment {
            options.push(format!("Environment=\"{key}={value}\""));
        }
        format!(
            "[Unit]\nDescription=Homebrew generated unit for {}\n\n[Install]\nWantedBy=default.target\n\n[Service]\n{}\n",
            self.formula,
            options.join("\n")
        )
    }

    /// The systemd timer of an interval or cron service.
    pub fn to_systemd_timer(&self) -> String {
        let mut options = Vec::new();
        if self.run_type == RunType::Cron {
            options.push("Persistent=true".to_owned());
        }
        if let (RunType::Interval, Some(interval)) = (self.run_type, self.interval) {
            options.push(format!("OnUnitActiveSec={interval}"));
        }
        if self.run_type == RunType::Cron {
            let cron = self.cron.unwrap_or_default();
            let two =
                |value: Option<i64>| value.map_or_else(|| "*".to_owned(), |v| format!("{v:02}"));
            let raw = |value: Option<i64>| value.map_or_else(|| "*".to_owned(), |v| v.to_string());
            let weekday = match cron.weekday {
                Some(day @ 0..=7) => {
                    format!(
                        "{} ",
                        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][day as usize % 7]
                    )
                }
                _ => String::new(),
            };
            options.push(format!(
                "OnCalendar={weekday}*-{}-{} {}:{}:00",
                raw(cron.month),
                raw(cron.day),
                two(cron.hour),
                two(cron.minute)
            ));
        }
        format!(
            "[Unit]\nDescription=Homebrew generated timer for {}\n\n[Install]\nWantedBy=timers.target\n\n[Timer]\nUnit={}.service\n{}\n",
            self.formula,
            self.service_name,
            options.join("\n")
        )
    }
}

/// brew's `effective_environment_variables`: the record's variables, then
/// `KEY=value` lines from `<user config home>/services/<formula>.env`.
fn effective_environment(
    mut environment: Vec<(String, String)>,
    formula: &str,
    cx: &SpecContext<'_>,
) -> Vec<(String, String)> {
    let file = cx
        .user_config_home
        .join("services")
        .join(format!("{formula}.env"));
    let Ok(meta) = std::fs::metadata(&file) else {
        return environment;
    };
    if !meta.is_file() {
        return environment;
    }
    let shown = file.display();
    if cx.root {
        crate::ui::warn(&format!(
            "Skipping {shown}: user env overrides are not supported for root services."
        ));
        return environment;
    }
    let mode = meta.permissions().mode();
    if mode & 0o002 != 0 {
        crate::ui::warn(&format!("Skipping {shown}: file is world-writable."));
        return environment;
    }
    if mode & 0o020 != 0 {
        crate::ui::warn(&format!("Skipping {shown}: file is group-writable."));
        return environment;
    }
    let Ok(text) = std::fs::read_to_string(&file) else {
        return environment;
    };
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line
            .split_once('=')
            .filter(|(key, _)| !key.trim().is_empty())
        else {
            crate::ui::warn(&format!("Skipping invalid line in {shown}: {line}"));
            continue;
        };
        let (key, value) = (key.trim().to_owned(), value.trim().to_owned());
        match environment
            .iter_mut()
            .find(|(existing, _)| *existing == key)
        {
            Some(entry) => entry.1 = value,
            None => environment.push((key, value)),
        }
    }
    environment
}

/// A property-list value. Dictionaries are written with sorted keys, like
/// the `plist` gem.
enum Plist {
    String(String),
    Integer(i64),
    Bool(bool),
    Array(Vec<Plist>),
    Dict(Vec<(String, Plist)>),
}

/// `CGI.escapeHTML`.
fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

impl Plist {
    fn write(&self, level: usize, out: &mut String) {
        let indent = "\t".repeat(level);
        match self {
            Plist::String(text) if text.is_empty() => out.push_str(&format!("{indent}<string/>\n")),
            Plist::String(text) => {
                out.push_str(&format!("{indent}<string>{}</string>\n", escape_xml(text)))
            }
            Plist::Integer(value) => out.push_str(&format!("{indent}<integer>{value}</integer>\n")),
            Plist::Bool(value) => out.push_str(&format!("{indent}<{value}/>\n")),
            Plist::Array(items) if items.is_empty() => out.push_str(&format!("{indent}<array/>\n")),
            Plist::Array(items) => {
                out.push_str(&format!("{indent}<array>\n"));
                for item in items {
                    item.write(level + 1, out);
                }
                out.push_str(&format!("{indent}</array>\n"));
            }
            Plist::Dict(entries) if entries.is_empty() => {
                out.push_str(&format!("{indent}<dict/>\n"))
            }
            Plist::Dict(entries) => {
                let mut sorted: Vec<&(String, Plist)> = entries.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                out.push_str(&format!("{indent}<dict>\n"));
                for (key, value) in sorted {
                    out.push_str(&format!("{indent}\t<key>{}</key>\n", escape_xml(key)));
                    value.write(level + 1, out);
                }
                out.push_str(&format!("{indent}</dict>\n"));
            }
        }
    }
}

/// `Utils::Service.systemd_quote`.
fn systemd_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// `Utils::Shell.sh_quote`: `Shellwords.escape` that keeps `~` unescaped.
pub fn sh_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("'\n'"),
            'A'..='Z'
            | 'a'..='z'
            | '0'..='9'
            | '_'
            | '-'
            | '.'
            | ','
            | ':'
            | '+'
            | '/'
            | '@'
            | '~' => out.push(ch),
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}

/// Write `<keg>/sh.brew.<name>.plist` and `.service` (plus `.timer` for
/// timed services) the way brew's `install_service` does after a pour.
/// Formulae without a run command get no files. Returns the files written.
pub fn write_keg_service_files(
    config: &Config,
    keg: &Path,
    name: &str,
    record: &FormulaRecord,
) -> Result<Vec<PathBuf>> {
    // Like brew, keg files are written on every OS, with or without a
    // service manager, so only the environment is read here.
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let user_config_home = var("XDG_CONFIG_HOME")
        .or_else(|| var("HOMEBREW_XDG_CONFIG_HOME"))
        .map(|dir| PathBuf::from(dir).join("homebrew"))
        .unwrap_or_else(|| home.join(".homebrew"));
    let root = var("USER").is_some_and(|user| user == "root");
    let cx = SpecContext {
        os: config.platform.os,
        paths: &config.paths,
        home: &home,
        user_config_home: &user_config_home,
        root,
    };
    let Some(spec) = ServiceSpec::from_record(name, record, &cx) else {
        return Ok(Vec::new());
    };
    if !spec.has_command() {
        return Ok(Vec::new());
    }
    let mut written = Vec::new();
    let mut write = |path: PathBuf, text: &str| -> Result<()> {
        crate::store::write_atomic(&path, text.as_bytes())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .with_context(|| format!("set the mode of {} to 0644", path.display()))?;
        written.push(path);
        Ok(())
    };
    write(
        keg.join(format!("{}.service", spec.service_name)),
        &spec.to_systemd_unit(),
    )?;
    if spec.timed() {
        write(
            keg.join(format!("{}.timer", spec.service_name)),
            &spec.to_systemd_timer(),
        )?;
    }
    let plist = spec.to_plist();
    write(keg.join(format!("{}.plist", spec.plist_name)), &plist)?;
    let log = config.paths.prefix.join("var/log");
    if plist.contains(log.to_string_lossy().as_ref()) {
        std::fs::create_dir_all(&log).with_context(|| format!("create {}", log.display()))?;
    }
    Ok(written)
}

/// The `Label` of a property list file, read without a full plist parser.
/// Binary property lists are converted with `plutil` first, like brew.
pub fn plist_label(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = if bytes.starts_with(b"bplist00") {
        let output = Command::new("/usr/bin/plutil")
            .args(["-convert", "xml1", "-o", "-"])
            .arg(path)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8(output.stdout).ok()?
    } else {
        String::from_utf8(bytes).ok()?
    };
    plist_string(&text, "Label").filter(|label| !label.is_empty())
}

/// The string value of a top-level key in an XML property list.
pub fn plist_string(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("<key>{key}</key>"))?;
    let rest = &text[at..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")? + start;
    let between = &rest[rest.find("</key>")? + "</key>".len()..start - "<string>".len()];
    // The value must be the element right after the key.
    if !between.trim().is_empty() {
        return None;
    }
    Some(
        rest[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// The running service manager and the user it runs for.
#[derive(Debug, Clone)]
pub struct System {
    pub manager: Manager,
    pub os: Os,
    pub paths: Paths,
    pub home: PathBuf,
    pub user: String,
    pub uid: u32,
    pub root: bool,
    pub user_config_home: PathBuf,
    /// `FERMENT_SERVICES_DRY_RUN=1`: print state-changing commands instead
    /// of running them.
    pub dry_run: bool,
}

/// The message brew prints when neither launchctl nor systemctl exists.
pub const MISSING_MANAGER: &str = "`fm services` is supported only on macOS or Linux (with systemd)! Install systemd, or manage the service by hand with the program in the formula's `opt` directory.";

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

impl System {
    /// Read the environment once: `HOME`, `USER`, `XDG_CONFIG_HOME`,
    /// `FERMENT_SERVICES_DRY_RUN`, and the effective user id.
    pub fn from_env(config: &Config) -> Result<System> {
        let os = config.platform.os;
        let manager = match os {
            Os::Macos => Manager::Launchd,
            Os::Linux if which("systemctl").is_some() => Manager::Systemd,
            Os::Linux => bail!(MISSING_MANAGER),
        };
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = var("HOME").map(PathBuf::from).context(
            "HOME is not set. Set HOME to your home directory and run the command again",
        )?;
        // A new file is owned by the effective user id; this avoids `unsafe`
        // calls into libc.
        let uid = tempfile::tempfile_in(&config.paths.temp)
            .or_else(|_| tempfile::tempfile())
            .and_then(|file| file.metadata())
            .map(|meta| meta.uid())
            .context("create a temporary file to find the current user id. Check that TMPDIR is writable")?;
        let user = var("USER")
            .map(|user| user.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                Command::new("/usr/bin/whoami")
                    .output()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .unwrap_or_default()
            });
        let user_config_home = var("XDG_CONFIG_HOME")
            .or_else(|| var("HOMEBREW_XDG_CONFIG_HOME"))
            .map(|dir| PathBuf::from(dir).join("homebrew"))
            .unwrap_or_else(|| home.join(".homebrew"));
        Ok(System {
            manager,
            os,
            paths: config.paths.clone(),
            home,
            user,
            uid,
            root: uid == 0,
            user_config_home,
            dry_run: var("FERMENT_SERVICES_DRY_RUN").is_some_and(|value| value != "0"),
        })
    }

    pub fn spec_context(&self) -> SpecContext<'_> {
        SpecContext {
            os: self.os,
            paths: &self.paths,
            home: &self.home,
            user_config_home: &self.user_config_home,
            root: self.root,
        }
    }

    /// `/Library/LaunchDaemons` or `/usr/lib/systemd/system`.
    pub fn boot_path(&self) -> PathBuf {
        match self.manager {
            Manager::Launchd => PathBuf::from("/Library/LaunchDaemons"),
            Manager::Systemd => PathBuf::from("/usr/lib/systemd/system"),
        }
    }

    /// `~/Library/LaunchAgents` or `~/.config/systemd/user`, from `HOME`.
    pub fn user_path(&self) -> PathBuf {
        match self.manager {
            Manager::Launchd => self.home.join("Library/LaunchAgents"),
            Manager::Systemd => self.home.join(".config/systemd/user"),
        }
    }

    /// Where service files are registered: the boot path as root, else the user path.
    pub fn dest_dir(&self) -> PathBuf {
        if self.root {
            self.boot_path()
        } else {
            self.user_path()
        }
    }

    /// The launchd domain: `system` as root, else `gui/<uid>`.
    pub fn domain_target(&self) -> String {
        if self.root {
            "system".to_owned()
        } else {
            format!("gui/{}", self.uid)
        }
    }

    /// Domains a label may be loaded in.
    pub fn candidate_domains(&self) -> Vec<String> {
        let mut domains = vec![self.domain_target()];
        if !self.root {
            for domain in [format!("user/{}", self.uid), format!("gui/{}", self.uid)] {
                if !domains.contains(&domain) {
                    domains.push(domain);
                }
            }
        }
        domains
    }

    /// `systemctl --user` or `systemctl --system`.
    fn systemctl_scope(&self) -> &'static str {
        if self.root { "--system" } else { "--user" }
    }

    /// The one function that changes service manager state: `launchctl
    /// bootstrap/bootout/enable/stop` and every `systemctl` verb that starts,
    /// stops, enables, disables or reloads units. Returns the exit code.
    /// With `FERMENT_SERVICES_DRY_RUN=1` it prints `Would run: <command>` and
    /// returns 0 without running anything.
    pub fn change(&self, args: &[&str], echo: bool) -> Result<i32> {
        let (program, full): (&str, Vec<&str>) = match self.manager {
            Manager::Launchd => ("launchctl", args.to_vec()),
            Manager::Systemd => {
                let mut full = vec![self.systemctl_scope()];
                full.extend_from_slice(args);
                ("systemctl", full)
            }
        };
        if self.dry_run {
            crate::ui::say(format_args!("Would run: {program} {}", full.join(" ")));
            return Ok(0);
        }
        let mut command = Command::new(program);
        command.args(&full);
        if !echo {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let status = command
            .status()
            .with_context(|| format!("run `{program} {}`", full.join(" ")))?;
        Ok(status.code().unwrap_or(-1))
    }

    /// A read-only query (`launchctl list/print`, `systemctl status`):
    /// standard output and whether it exited 0.
    pub fn query(&self, args: &[&str]) -> (String, bool) {
        let mut command = match self.manager {
            Manager::Launchd => Command::new("launchctl"),
            Manager::Systemd => {
                let mut command = Command::new("systemctl");
                command.arg(self.systemctl_scope());
                command
            }
        };
        match command
            .args(args)
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => (
                String::from_utf8_lossy(&output.stdout)
                    .trim_end()
                    .to_owned(),
                output.status.success(),
            ),
            Err(_) => (String::new(), false),
        }
    }

    /// Loaded jobs: one `launchctl list` call, or the running systemd units.
    pub fn loaded_jobs(&self) -> Jobs {
        match self.manager {
            Manager::Launchd => Jobs::parse_launchctl_list(&self.query(&["list"]).0),
            Manager::Systemd => {
                let (text, _) = self.query(&[
                    "list-units",
                    "--type=service",
                    "--state=running",
                    "--no-pager",
                    "--no-legend",
                ]);
                let mut jobs = Jobs::default();
                for line in text.lines() {
                    if let Some(unit) = line
                        .split_whitespace()
                        .find(|word| word.ends_with(".service"))
                    {
                        jobs.labels
                            .insert(unit.trim_end_matches(".service").to_owned(), (None, None));
                        jobs.order
                            .push(unit.trim_end_matches(".service").to_owned());
                    }
                }
                jobs
            }
        }
    }
}

/// Loaded launchd jobs from `launchctl list`: label → (pid, last exit status).
#[derive(Debug, Default, Clone)]
pub struct Jobs {
    pub labels: HashMap<String, (Option<u32>, Option<i64>)>,
    pub order: Vec<String>,
}

impl Jobs {
    /// Parse `PID\tStatus\tLabel` lines. A `-` PID means not running; a
    /// negative status is a signal, which brew does not report as an exit code.
    pub fn parse_launchctl_list(text: &str) -> Jobs {
        let mut jobs = Jobs::default();
        for line in text.lines().skip_while(|line| line.starts_with("PID")) {
            let mut fields = line.split('\t');
            let (Some(pid), Some(status), Some(label)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let pid = pid.trim().parse().ok().filter(|pid| *pid > 0);
            // brew reads `last exit code` from `launchctl print`, which is
            // `(never exited)` for a running job, so a running job has none.
            let status = status
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|code| *code >= 0 && pid.is_none());
            jobs.labels.insert(label.trim().to_owned(), (pid, status));
            jobs.order.push(label.trim().to_owned());
        }
        jobs
    }

    /// Labels that look like Homebrew services (`sh.brew.x`, `homebrew.mxcl.x`,
    /// `homebrew.x`), with the formula name each one names.
    pub fn brew_labels(&self) -> Vec<(String, String)> {
        self.order
            .iter()
            .filter_map(|label| Some((label.clone(), formula_from_label(label)?)))
            .collect()
    }
}

/// The formula a service label or file name refers to: `sh.brew.redis` →
/// `redis`, `homebrew.mxcl.mysql@8.4.plist` → `mysql@8.4`.
pub fn formula_from_label(label: &str) -> Option<String> {
    let label = label
        .strip_suffix(".plist")
        .or_else(|| label.strip_suffix(".service"))
        .unwrap_or(label);
    let name = label
        .strip_prefix("sh.brew.")
        .or_else(|| label.strip_prefix("homebrew.mxcl."))
        .or_else(|| label.strip_prefix("homebrew."))?;
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '+' | '-' | '.' | '@'));
    valid.then(|| name.to_owned())
}

/// What the service manager reports about one service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// The label that matched (`active_service_name`).
    pub label: String,
    pub loaded: bool,
    pub pid: Option<u32>,
    pub exit_code: Option<i64>,
    pub loaded_file: Option<String>,
    /// The status output was empty (brew's `unknown` state).
    pub blank: bool,
}

/// Parse `launchctl print <domain>/<label>`: `pid = N`, `last exit code = N`
/// and `path = <file>`.
pub fn parse_launchctl_print(label: &str, text: &str) -> Status {
    let value = |key: &str| {
        text.lines().find_map(|line| {
            line.trim_start()
                .strip_prefix(key)
                .map(str::trim)
                .map(str::to_owned)
        })
    };
    Status {
        label: label.to_owned(),
        loaded: !text.trim().is_empty(),
        pid: value("pid = ")
            .and_then(|pid| pid.parse().ok())
            .filter(|pid| *pid > 0),
        exit_code: value("last exit code = ").and_then(|code| code.parse().ok()),
        loaded_file: value("path = "),
        blank: text.trim().is_empty(),
    }
}

/// Parse `systemctl status <unit>` with brew's patterns.
pub fn parse_systemctl_status(label: &str, text: &str, success: bool) -> Status {
    let pid = text.find("Main PID: ").and_then(|at| {
        let rest = &text[at + "Main PID: ".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let after = &rest[digits.len()..];
        if after.starts_with(" (") && !after.starts_with(" (code=") {
            digits.parse().ok().filter(|pid| *pid > 0)
        } else {
            None
        }
    });
    let exit_code = if let Some(at) = text.find("(code=exited, status=") {
        let rest = &text[at + "(code=exited, status=".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        Some(digits.parse().unwrap_or(0))
    } else if text.contains("(dead)") {
        Some(0)
    } else {
        None
    };
    let loaded_file = text.find("Loaded: ").and_then(|at| {
        let line = text[at..].lines().next()?;
        let open = line.find(" (")?;
        let rest = &line[open + 2..];
        Some(rest[..rest.find(';')?].to_owned())
    });
    Status {
        label: label.to_owned(),
        loaded: success && !text.is_empty(),
        pid,
        exit_code,
        loaded_file,
        blank: text.is_empty(),
    }
}

/// One formula's service as `fm services` sees it (brew's `FormulaWrapper`).
pub struct Service<'a> {
    pub sys: &'a System,
    pub name: String,
    pub spec: Option<ServiceSpec>,
    /// `opt/<name>` when opt-linked, else the newest keg (brew's
    /// `any_installed_prefix`), else the `opt` path that does not exist yet.
    pub prefix: PathBuf,
    pub installed: bool,
    /// A label found in `launchctl list` (`services cleanup`), which
    /// overrides the names derived from the formula.
    pub label: Option<String>,
}

/// The state words of `brew services list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Started,
    Scheduled,
    Stopped,
    None,
    Error,
    Unknown,
    Other,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Started => "started",
            State::Scheduled => "scheduled",
            State::Stopped => "stopped",
            State::None => "none",
            State::Error => "error",
            State::Unknown => "unknown",
            State::Other => "other",
        }
    }
}

impl<'a> Service<'a> {
    pub fn new(sys: &'a System, name: &str, spec: Option<ServiceSpec>) -> Service<'a> {
        let opt = sys.paths.opt().join(name);
        let mut kegs = crate::cellar::kegs(&sys.paths, name);
        let installed = !kegs.is_empty();
        let prefix = if opt.exists() {
            opt
        } else {
            kegs.pop().map_or(opt, |keg| keg.path)
        };
        Service {
            sys,
            name: name.to_owned(),
            spec,
            prefix,
            installed,
            label: None,
        }
    }

    /// The label (launchd) or unit name (systemd) the service is loaded as.
    pub fn service_name(&self) -> String {
        if let Some(label) = &self.label {
            return label.clone();
        }
        match (&self.spec, self.sys.manager) {
            (Some(spec), Manager::Launchd) => spec.plist_name.clone(),
            (Some(spec), Manager::Systemd) => spec.service_name.clone(),
            (None, _) => format!("sh.brew.{}", self.name),
        }
    }

    /// The service name plus the canonical and legacy names brew still
    /// recognises, unless the formula names its service explicitly.
    pub fn service_names(&self) -> Vec<String> {
        if let Some(label) = &self.label {
            return vec![label.clone()];
        }
        let explicit = self
            .spec
            .as_ref()
            .is_some_and(|spec| match self.sys.manager {
                Manager::Launchd => spec.plist_name_explicit,
                Manager::Systemd => spec.service_name_explicit,
            });
        if explicit {
            return vec![self.service_name()];
        }
        let legacy = match self.sys.manager {
            Manager::Launchd => format!("homebrew.mxcl.{}", self.name),
            Manager::Systemd => format!("homebrew.{}", self.name),
        };
        let mut names = vec![self.service_name()];
        for name in [format!("sh.brew.{}", self.name), legacy] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    fn file_name(&self, label: &str) -> String {
        format!("{label}{}", self.sys.manager.extension())
    }

    /// The service files in the keg, such as `opt/redis/sh.brew.redis.plist`.
    pub fn source_files(&self) -> Vec<PathBuf> {
        self.service_names()
            .iter()
            .map(|name| self.prefix.join(self.file_name(name)))
            .collect()
    }

    /// The first keg service file that exists, else the first candidate.
    pub fn source_file(&self) -> PathBuf {
        let mut files = self.source_files();
        let at = files.iter().position(|file| file.exists()).unwrap_or(0);
        files.swap_remove(at)
    }

    /// Where the service file is registered, for every name.
    pub fn destinations(&self) -> Vec<PathBuf> {
        let dir = self.sys.dest_dir();
        self.service_names()
            .iter()
            .map(|name| dir.join(self.file_name(name)))
            .collect()
    }

    pub fn dest(&self) -> PathBuf {
        self.destinations().swap_remove(0)
    }

    pub fn timer_destinations(&self) -> Vec<PathBuf> {
        let dir = self.sys.dest_dir();
        self.service_names()
            .iter()
            .map(|name| dir.join(format!("{name}.timer")))
            .collect()
    }

    /// The formula's service block has a run command, so files are generated.
    pub fn generated(&self) -> bool {
        self.spec.as_ref().is_some_and(ServiceSpec::has_command)
    }

    pub fn timed(&self) -> bool {
        self.spec.as_ref().is_some_and(ServiceSpec::timed)
    }

    pub fn keeps_alive(&self) -> bool {
        self.spec.as_ref().is_some_and(ServiceSpec::keeps_alive)
    }

    /// The formula defines a service, or its keg ships a service file.
    pub fn is_service(&self) -> bool {
        self.spec.is_some() || self.source_files().iter().any(|file| file.exists())
    }

    /// The service file text: generated from the formula, else read from the keg.
    pub fn contents(&self) -> Result<String> {
        if let Some(spec) = self.spec.as_ref().filter(|spec| spec.has_command()) {
            return Ok(match self.sys.manager {
                Manager::Launchd => spec.to_plist(),
                Manager::Systemd => spec.to_systemd_unit(),
            });
        }
        let file = self.source_file();
        std::fs::read_to_string(&file).with_context(|| {
            format!(
                "Formula `{}` has not implemented #plist, #service or provided a locatable service file ({} is missing). Reinstall it with `fm reinstall {}`, or pass a service file with `--file=`",
                self.name,
                file.display(),
                self.name
            )
        })
    }

    /// The systemd timer text of a timed service.
    pub fn timer_contents(&self) -> Result<String> {
        if let Some(spec) = self.spec.as_ref().filter(|spec| spec.has_command()) {
            return Ok(spec.to_systemd_timer());
        }
        let file = self.prefix.join(format!("{}.timer", self.service_name()));
        std::fs::read_to_string(&file)
            .with_context(|| format!("read the timer file {}", file.display()))
    }

    /// Labels launchd may know the service by: its names plus the `Label`
    /// of the keg and registered property lists.
    pub fn launchd_labels(&self) -> Vec<String> {
        let mut labels = self.service_names();
        if self.label.is_some() {
            return labels;
        }
        let mut files = self.source_files();
        files.extend(self.destinations());
        for file in files {
            if let Some(label) = plist_label(&file)
                && !labels.contains(&label)
            {
                labels.push(label);
            }
        }
        labels
    }

    /// The service state. On launchd `jobs` is one `launchctl list`
    /// snapshot; on systemd each name is asked with `systemctl status`.
    pub fn status(&self, jobs: &Jobs) -> Status {
        let mut found: Option<Status> = None;
        let mut consider = |candidate: Status| {
            let running = candidate.pid.is_some();
            if running || found.is_none() {
                found = Some(candidate);
            }
            running
        };
        match self.sys.manager {
            Manager::Launchd => {
                for label in self.launchd_labels() {
                    let Some((pid, exit_code)) = jobs.labels.get(&label) else {
                        continue;
                    };
                    let candidate = Status {
                        label,
                        loaded: true,
                        pid: *pid,
                        exit_code: *exit_code,
                        loaded_file: None,
                        blank: false,
                    };
                    if consider(candidate) {
                        break;
                    }
                }
            }
            Manager::Systemd => {
                for name in self.service_names() {
                    let (text, success) = self.sys.query(&["status", &self.file_name(&name)]);
                    if !text.is_empty() && consider(parse_systemctl_status(&name, &text, success)) {
                        break;
                    }
                }
            }
        }
        found.unwrap_or_else(|| Status {
            label: self.service_name(),
            blank: true,
            ..Status::default()
        })
    }

    /// The detailed launchd status from `launchctl print` (pid, last exit
    /// code and the loaded file) for a loaded label.
    pub fn print_status(&self, label: &str) -> Option<Status> {
        if self.sys.manager != Manager::Launchd {
            return None;
        }
        self.sys.candidate_domains().iter().find_map(|domain| {
            let (text, success) = self.sys.query(&["print", &format!("{domain}/{label}")]);
            (success && !text.is_empty()).then(|| parse_launchctl_print(label, &text))
        })
    }

    /// Names the service is loaded as right now.
    pub fn loaded_names(&self, jobs: &Jobs) -> Vec<String> {
        match self.sys.manager {
            Manager::Launchd => self
                .launchd_labels()
                .into_iter()
                .filter(|label| jobs.labels.contains_key(label))
                .collect(),
            Manager::Systemd => self
                .service_names()
                .into_iter()
                .filter(|name| {
                    (self.timed() && self.sys.query(&["status", &format!("{name}.timer")]).1)
                        || self.sys.query(&["status", &format!("{name}.service")]).1
                })
                .collect(),
        }
    }

    /// A service file is registered in the boot or the user directory.
    pub fn file_present(&self) -> bool {
        self.boot_file_present() || self.user_file_present()
    }

    fn boot_file_present(&self) -> bool {
        let dir = self.sys.boot_path();
        self.service_names()
            .iter()
            .any(|name| dir.join(self.file_name(name)).exists())
    }

    fn user_file_present(&self) -> bool {
        let dir = self.sys.user_path();
        self.service_names()
            .iter()
            .any(|name| dir.join(self.file_name(name)).exists())
    }

    /// The registered file for the active label, else any registered file.
    pub fn registered_destination(&self, active: &str) -> PathBuf {
        let active = self.sys.dest_dir().join(self.file_name(active));
        if active.exists() {
            return active;
        }
        self.destinations()
            .into_iter()
            .find(|file| file.exists())
            .unwrap_or_else(|| self.dest())
    }

    /// The user the service runs as: the plist `UserName`, else root for
    /// the boot directory and the current user for the user directory.
    pub fn owner(&self, active: &str) -> Option<String> {
        if self.sys.manager == Manager::Launchd {
            let registered = self.registered_destination(active);
            if registered.exists() {
                let user_name = std::fs::read_to_string(&registered)
                    .ok()
                    .and_then(|text| plist_string(&text, "UserName"))
                    .filter(|name| !name.is_empty());
                if user_name.is_some() {
                    return user_name;
                }
                let dir = registered.parent();
                if dir == Some(self.sys.boot_path().as_path()) {
                    return Some("root".to_owned());
                }
                if dir == Some(self.sys.user_path().as_path()) {
                    return Some(self.sys.user.clone());
                }
            }
        }
        if self.boot_file_present() {
            return Some("root".to_owned());
        }
        self.user_file_present().then(|| self.sys.user.clone())
    }

    /// brew's status word.
    pub fn state(&self, status: &Status) -> State {
        if status.pid.is_some() {
            State::Started
        } else if !status.loaded {
            State::None
        } else if status.exit_code == Some(0) {
            if self.timed() {
                State::Scheduled
            } else {
                State::Stopped
            }
        } else if status.exit_code.is_some() {
            State::Error
        } else if status.blank {
            State::Unknown
        } else {
            State::Other
        }
    }

    /// brew's `FormulaWrapper#to_hash`, in its key order.
    pub fn to_json(&self, status: &Status) -> serde_json::Map<String, Value> {
        let present = self.file_present();
        let file = if present {
            self.registered_destination(&status.label)
        } else {
            self.source_file()
        };
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::from);
        let mut map = serde_json::Map::new();
        map.insert("name".into(), Value::from(self.name.clone()));
        map.insert("service_name".into(), Value::from(status.label.clone()));
        map.insert("running".into(), Value::from(status.pid.is_some()));
        map.insert("loaded".into(), Value::from(status.loaded));
        map.insert("schedulable".into(), Value::from(self.timed()));
        map.insert("pid".into(), status.pid.map_or(Value::Null, Value::from));
        map.insert(
            "exit_code".into(),
            status.exit_code.map_or(Value::Null, Value::from),
        );
        map.insert("user".into(), text(&self.owner(&status.label)));
        map.insert("status".into(), Value::from(self.state(status).as_str()));
        map.insert(
            "file".into(),
            Value::from(file.to_string_lossy().into_owned()),
        );
        map.insert("registered".into(), Value::from(present));
        map.insert("loaded_file".into(), text(&status.loaded_file));
        if let Some(spec) = self.spec.as_ref().filter(|spec| spec.has_command()) {
            map.insert("command".into(), Value::from(spec.manual_command()));
            map.insert("working_dir".into(), text(&spec.working_dir));
            map.insert("root_dir".into(), text(&spec.root_dir));
            map.insert("log_path".into(), text(&spec.log_path));
            map.insert("error_log_path".into(), text(&spec.error_log_path));
            map.insert(
                "interval".into(),
                spec.interval.map_or(Value::Null, Value::from),
            );
            map.insert(
                "cron".into(),
                spec.cron.map_or(Value::Null, |cron| cron.to_json()),
            );
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Arch, Platform};
    use serde_json::json;

    fn paths() -> Paths {
        let platform = Platform {
            os: Os::Macos,
            arch: Arch::Arm64,
            macos_version: Some((15, 0)),
        };
        Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(PathBuf::from("/opt/homebrew")),
            "HOME" => Some(PathBuf::from("/Users/test")),
            _ => None,
        })
    }

    fn spec(name: &str, record: Value, os: Os) -> ServiceSpec {
        let record: FormulaRecord = serde_json::from_value(record).unwrap();
        let paths = paths();
        let cx = SpecContext {
            os,
            paths: &paths,
            home: Path::new("/Users/test"),
            user_config_home: Path::new("/nonexistent/ferment-test"),
            root: false,
        };
        ServiceSpec::from_record(name, &record, &cx).unwrap()
    }

    fn redis() -> ServiceSpec {
        spec(
            "redis",
            json!({
                "service_args": [[":run_type", ":immediate"], [":working_dir", "$HOMEBREW_PREFIX/var"], [":log_path", "$HOMEBREW_PREFIX/var/log/redis.log"], [":error_log_path", "$HOMEBREW_PREFIX/var/log/redis.log"], [":keep_alive", {":always": true}]],
                "service_run_args": [["$HOMEBREW_PREFIX/opt/redis/bin/redis-server", "$HOMEBREW_PREFIX/etc/redis.conf"]]
            }),
            Os::Macos,
        )
    }

    fn postgresql() -> ServiceSpec {
        spec(
            "postgresql@17",
            json!({
                "service_args": [[":environment_variables", {":LC_ALL": "en_US.UTF-8"}], [":run_type", ":immediate"], [":working_dir", "$HOMEBREW_PREFIX"], [":log_path", "$HOMEBREW_PREFIX/var/log/postgresql@17.log"], [":error_log_path", "$HOMEBREW_PREFIX/var/log/postgresql@17.log"], [":stop_timeout", 120], [":keep_alive", {":always": true}]],
                "service_run_args": [["$HOMEBREW_PREFIX/opt/postgresql@17/bin/postgres", "-D", "$HOMEBREW_PREFIX/var/postgresql@17"]]
            }),
            Os::Macos,
        )
    }

    // Golden files: /opt/homebrew/opt/redis/sh.brew.redis.plist and .service
    // as brew 5 wrote them at install time.
    const REDIS_PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>KeepAlive</key>\n\t<true/>\n\t<key>Label</key>\n\t<string>sh.brew.redis</string>\n\t<key>LimitLoadToSessionType</key>\n\t<array>\n\t\t<string>Aqua</string>\n\t\t<string>Background</string>\n\t\t<string>LoginWindow</string>\n\t\t<string>StandardIO</string>\n\t\t<string>System</string>\n\t</array>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/opt/homebrew/opt/redis/bin/redis-server</string>\n\t\t<string>/opt/homebrew/etc/redis.conf</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>StandardErrorPath</key>\n\t<string>/opt/homebrew/var/log/redis.log</string>\n\t<key>StandardOutPath</key>\n\t<string>/opt/homebrew/var/log/redis.log</string>\n\t<key>WorkingDirectory</key>\n\t<string>/opt/homebrew/var</string>\n</dict>\n</plist>\n";
    const REDIS_UNIT: &str = "[Unit]\nDescription=Homebrew generated unit for redis\n\n[Install]\nWantedBy=default.target\n\n[Service]\nType=simple\nExecStart=\"/opt/homebrew/opt/redis/bin/redis-server\" \"/opt/homebrew/etc/redis.conf\"\nRestart=on-failure\nWorkingDirectory=/opt/homebrew/var\nStandardOutput=append:/opt/homebrew/var/log/redis.log\nStandardError=append:/opt/homebrew/var/log/redis.log\n";
    const POSTGRESQL_PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>LC_ALL</key>\n\t\t<string>en_US.UTF-8</string>\n\t</dict>\n\t<key>ExitTimeOut</key>\n\t<integer>120</integer>\n\t<key>KeepAlive</key>\n\t<true/>\n\t<key>Label</key>\n\t<string>sh.brew.postgresql@17</string>\n\t<key>LimitLoadToSessionType</key>\n\t<array>\n\t\t<string>Aqua</string>\n\t\t<string>Background</string>\n\t\t<string>LoginWindow</string>\n\t\t<string>StandardIO</string>\n\t\t<string>System</string>\n\t</array>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/opt/homebrew/opt/postgresql@17/bin/postgres</string>\n\t\t<string>-D</string>\n\t\t<string>/opt/homebrew/var/postgresql@17</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>StandardErrorPath</key>\n\t<string>/opt/homebrew/var/log/postgresql@17.log</string>\n\t<key>StandardOutPath</key>\n\t<string>/opt/homebrew/var/log/postgresql@17.log</string>\n\t<key>WorkingDirectory</key>\n\t<string>/opt/homebrew</string>\n</dict>\n</plist>\n";
    const POSTGRESQL_UNIT: &str = "[Unit]\nDescription=Homebrew generated unit for postgresql@17\n\n[Install]\nWantedBy=default.target\n\n[Service]\nType=simple\nExecStart=\"/opt/homebrew/opt/postgresql@17/bin/postgres\" \"-D\" \"/opt/homebrew/var/postgresql@17\"\nRestart=on-failure\nTimeoutStopSec=120\nWorkingDirectory=/opt/homebrew\nStandardOutput=append:/opt/homebrew/var/log/postgresql@17.log\nStandardError=append:/opt/homebrew/var/log/postgresql@17.log\nEnvironment=\"LC_ALL=en_US.UTF-8\"\n";

    #[test]
    fn plist_and_unit_match_the_files_brew_wrote() {
        assert_eq!(redis().to_plist(), REDIS_PLIST);
        assert_eq!(redis().to_systemd_unit(), REDIS_UNIT);
        assert_eq!(postgresql().to_plist(), POSTGRESQL_PLIST);
        assert_eq!(postgresql().to_systemd_unit(), POSTGRESQL_UNIT);
    }

    #[test]
    fn colima_successful_exit_and_home_placeholder() {
        let colima = spec(
            "colima",
            json!({
                "service_args": [[":environment_variables", {":PATH": "$HOMEBREW_PREFIX/bin:/usr/bin"}], [":run_type", ":immediate"], [":working_dir", "/$HOME"], [":keep_alive", {":successful_exit": true}]],
                "service_run_args": [["$HOMEBREW_PREFIX/opt/colima/bin/colima", "start", "-f"]]
            }),
            Os::Macos,
        );
        let plist = colima.to_plist();
        assert!(plist.contains("\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<true/>\n\t</dict>\n"));
        assert!(colima.to_systemd_unit().contains("\nRestart=on-success\n"));
        assert_eq!(
            colima.manual_command(),
            "/opt/homebrew/opt/colima/bin/colima start -f"
        );
    }

    #[test]
    fn cron_interval_sockets_and_names() {
        let logrotate = spec(
            "logrotate",
            json!({"service_args": [[":run_type", ":cron"], [":cron", "25 6 * * 1"]], "service_run_args": [["$HOMEBREW_PREFIX/opt/logrotate/sbin/logrotate"]]}),
            Os::Linux,
        );
        assert!(logrotate.timed());
        assert!(logrotate.to_plist().contains(
            "\t<key>StartCalendarInterval</key>\n\t<dict>\n\t\t<key>Hour</key>\n\t\t<integer>6</integer>\n\t\t<key>Minute</key>\n\t\t<integer>25</integer>\n\t\t<key>Weekday</key>\n\t\t<integer>1</integer>\n\t</dict>\n"
        ));
        assert!(logrotate.to_systemd_timer().ends_with(
            "Unit=sh.brew.logrotate.service\nPersistent=true\nOnCalendar=Mon *-*-* 06:25:00\n"
        ));
        assert_eq!(logrotate.cron.unwrap().statement(), "25 6 * * 1");
        assert_eq!(
            logrotate.cron.unwrap().inspect(),
            "{Month: \"*\", Day: \"*\", Weekday: 1, Hour: 6, Minute: 25}"
        );

        let asimov = spec(
            "asimov",
            json!({"service_args": [[":run_type", ":interval"], [":interval", 86400], [":keep_alive", {":always": false}]], "service_run_args": ["$HOMEBREW_PREFIX/opt/asimov/bin/asimov"]}),
            Os::Macos,
        );
        assert_eq!(asimov.run, ["/opt/homebrew/opt/asimov/bin/asimov"]);
        let plist = asimov.to_plist();
        assert!(plist.contains("<key>StartInterval</key>\n\t<integer>86400</integer>"));
        assert!(!plist.contains("KeepAlive"));
        assert!(
            asimov
                .to_systemd_timer()
                .ends_with("Unit=sh.brew.asimov.service\nOnUnitActiveSec=86400\n")
        );
        assert!(!asimov.to_systemd_unit().contains("Restart="));

        let bitlbee = spec(
            "bitlbee",
            json!({"service_args": [[":sockets", "tcp://127.0.0.1:6667"], [":process_type", ":background"]], "service_run_args": [["/x & <y>"]]}),
            Os::Macos,
        );
        let plist = bitlbee.to_plist();
        assert!(plist.contains("\t<key>Sockets</key>\n\t<dict>\n\t\t<key>listeners</key>\n\t\t<dict>\n\t\t\t<key>SockNodeName</key>\n\t\t\t<string>127.0.0.1</string>\n\t\t\t<key>SockProtocol</key>\n\t\t\t<string>TCP</string>\n\t\t\t<key>SockServiceName</key>\n\t\t\t<string>6667</string>\n\t\t</dict>\n\t</dict>\n"));
        assert!(plist.contains("<string>/x &amp; &lt;y&gt;</string>"));
        assert!(plist.contains("<key>ProcessType</key>\n\t<string>Background</string>"));

        let dbus = spec(
            "dbus",
            json!({"service_name_args": {":macos": "org.freedesktop.dbus-session"}}),
            Os::Macos,
        );
        assert!(!dbus.has_command());
        assert!(dbus.plist_name_explicit);
        assert_eq!(dbus.plist_name, "org.freedesktop.dbus-session");

        let podman = spec(
            "podman",
            json!({"service_run_kwargs": {":linux": ["$HOMEBREW_PREFIX/opt/podman/bin/podman", "system", "service"]}}),
            Os::Macos,
        );
        assert!(!podman.has_command());
    }

    #[test]
    fn env_file_overrides_in_place_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("services")).unwrap();
        let file = dir.path().join("services/postgresql@17.env");
        std::fs::write(&file, "# comment\nLC_ALL = C\nPGDATA=/data\nbroken\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let record: FormulaRecord = serde_json::from_value(json!({
            "service_args": [[":environment_variables", {":LC_ALL": "en_US.UTF-8", ":TZ": "UTC"}]],
            "service_run_args": [["/bin/postgres"]]
        }))
        .unwrap();
        let paths = paths();
        let cx = SpecContext {
            os: Os::Linux,
            paths: &paths,
            home: Path::new("/Users/test"),
            user_config_home: dir.path(),
            root: false,
        };
        let spec = ServiceSpec::from_record("postgresql@17", &record, &cx).unwrap();
        assert_eq!(
            spec.environment,
            [
                ("LC_ALL".into(), "C".into()),
                ("TZ".into(), "UTC".into()),
                ("PGDATA".into(), "/data".into())
            ]
        );
        assert!(spec.to_systemd_unit().ends_with(
            "Environment=\"LC_ALL=C\"\nEnvironment=\"TZ=UTC\"\nEnvironment=\"PGDATA=/data\"\n"
        ));
    }

    #[test]
    fn status_parsers() {
        let jobs = Jobs::parse_launchctl_list(
            "PID\tStatus\tLabel\n1687\t0\tsh.brew.postgresql@17\n-\t78\thomebrew.mxcl.redis\n-\t-15\tsh.brew.x\n-\t0\tcom.apple.foo\n",
        );
        assert_eq!(jobs.labels["sh.brew.postgresql@17"], (Some(1687), None));
        assert_eq!(jobs.labels["homebrew.mxcl.redis"], (None, Some(78)));
        assert_eq!(jobs.labels["sh.brew.x"], (None, None));
        assert_eq!(
            jobs.brew_labels(),
            [
                (
                    "sh.brew.postgresql@17".to_owned(),
                    "postgresql@17".to_owned()
                ),
                ("homebrew.mxcl.redis".to_owned(), "redis".to_owned()),
                ("sh.brew.x".to_owned(), "x".to_owned())
            ]
        );
        let printed = parse_launchctl_print(
            "sh.brew.redis",
            "gui/501/sh.brew.redis = {\n\tactive count = 1\n\tpath = /Users/test/Library/LaunchAgents/sh.brew.redis.plist\n\tstate = running\n\tpid = 4242\n\tlast exit code = (never exited)\n}",
        );
        assert_eq!(printed.pid, Some(4242));
        assert_eq!(printed.exit_code, None);
        assert_eq!(
            printed.loaded_file.as_deref(),
            Some("/Users/test/Library/LaunchAgents/sh.brew.redis.plist")
        );
        let unit = parse_systemctl_status(
            "sh.brew.redis",
            "● sh.brew.redis.service - Homebrew generated unit for redis\n     Loaded: loaded (/home/u/.config/systemd/user/sh.brew.redis.service; enabled; preset: enabled)\n     Active: active (running)\n   Main PID: 917 (redis-server)\n",
            true,
        );
        assert_eq!(unit.pid, Some(917));
        assert_eq!(
            unit.loaded_file.as_deref(),
            Some("/home/u/.config/systemd/user/sh.brew.redis.service")
        );
        let failed = parse_systemctl_status("x", "Main PID: 12 (code=exited, status=3)\n", false);
        assert_eq!(
            (failed.pid, failed.exit_code, failed.loaded),
            (None, Some(3), false)
        );
    }

    #[test]
    fn quoting_and_labels() {
        assert_eq!(sh_quote("daemon off;"), "daemon\\ off\\;");
        assert_eq!(sh_quote("~/x"), "~/x");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(systemd_quote("a \"b\"\\"), "\"a \\\"b\\\"\\\\\"");
        assert_eq!(
            formula_from_label("homebrew.mxcl.mysql@8.4.plist").as_deref(),
            Some("mysql@8.4")
        );
        assert_eq!(formula_from_label("com.apple.x"), None);
        assert_eq!(
            plist_string(REDIS_PLIST, "Label").as_deref(),
            Some("sh.brew.redis")
        );
        assert_eq!(plist_string(REDIS_PLIST, "UserName"), None);
    }

    #[test]
    fn keg_files_are_written_like_brew() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Platform::detect();
        let mut config = Config::from_env();
        config.paths = Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(dir.path().join("prefix")),
            "HOME" => std::env::var_os("HOME").map(PathBuf::from),
            _ => None,
        });
        let keg = dir.path().join("keg");
        std::fs::create_dir_all(&keg).unwrap();
        let record: FormulaRecord = serde_json::from_value(json!({
            "service_args": [[":run_type", ":interval"], [":interval", 60], [":log_path", "$HOMEBREW_PREFIX/var/log/x.log"]],
            "service_run_args": [["$HOMEBREW_PREFIX/opt/x/bin/x"]]
        }))
        .unwrap();
        let written = write_keg_service_files(&config, &keg, "x", &record).unwrap();
        let names: Vec<String> = written
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            ["sh.brew.x.service", "sh.brew.x.timer", "sh.brew.x.plist"]
        );
        assert!(dir.path().join("prefix/var/log").is_dir());
        let mode = std::fs::metadata(&written[2]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }
}
