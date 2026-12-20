//! The one place that runs commands which change the system or the user
//! session: `sudo`, `installer`, `launchctl`, `osascript`, `pkgutil`,
//! `kextunload`, `killall`, `chown` and scripts shipped in casks.
//!
//! Builders elsewhere return [`SysCommand`] values so tests can assert the
//! exact command lines. [`run`] refuses to execute anything during unit
//! tests, prints instead of running with `--dry-run`, and refuses `sudo`
//! when `HOMEBREW_NO_SUDO` is set.

use anyhow::{Context as _, Result, bail};
use std::io::Write as _;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysCommand {
    pub program: String,
    pub args: Vec<String>,
    /// Run as root through `sudo -u root -E --`.
    pub sudo: bool,
    /// Extra environment, passed through `sudo` as `KEY=VALUE` words.
    pub env: Vec<(String, String)>,
    pub input: Option<String>,
}

impl SysCommand {
    pub fn new(program: &str, args: &[&str]) -> SysCommand {
        SysCommand {
            program: program.to_owned(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            sudo: false,
            env: Vec::new(),
            input: None,
        }
    }

    pub fn sudo(mut self, sudo: bool) -> SysCommand {
        self.sudo = sudo;
        self
    }

    pub fn arg(mut self, arg: impl Into<String>) -> SysCommand {
        self.args.push(arg.into());
        self
    }

    /// The full argument vector, with brew's `sudo` prefix when needed.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if self.sudo {
            argv.extend(["/usr/bin/sudo", "-u", "root"].map(str::to_owned));
            if std::env::var_os("SUDO_ASKPASS").is_some() {
                argv.push("-A".into());
            } else if crate::ui::mode() == crate::ui::Mode::Agent {
                // Agent mode never prompts: fail at once when sudo needs a password.
                argv.push("-n".into());
            }
            argv.push("-E".into());
            argv.extend(self.env.iter().map(|(key, value)| format!("{key}={value}")));
            argv.push("--".into());
        }
        argv.push(self.program.clone());
        argv.extend(self.args.iter().cloned());
        argv
    }

    /// A shell-quoted rendering for messages.
    pub fn display(&self) -> String {
        self.argv()
            .iter()
            .map(|word| {
                if !word.is_empty()
                    && word
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "-_./=:@%+,".contains(ch))
                {
                    word.clone()
                } else {
                    format!("'{}'", word.replace('\'', r"'\''"))
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Whether `sudo` may be used (`HOMEBREW_NO_SUDO` unset).
pub fn sudo_allowed() -> bool {
    std::env::var_os("HOMEBREW_NO_SUDO").is_none()
}

/// What happened when a command ran.
#[derive(Debug, Default)]
pub struct Ran {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    pub(super) fn checked(self, command: &SysCommand) -> Result<Self> {
        if !self.success {
            bail!("`{}` failed: {}", command.display(), self.stderr.trim());
        }
        Ok(self)
    }
}

/// Run `command`, or print it when `dry_run`. Output is captured unless
/// `print_output`, in which case it streams to the terminal.
pub fn run(command: &SysCommand, dry_run: bool, print_output: bool) -> Result<Ran> {
    Ok(run_with_status(command, dry_run, print_output)?.0)
}

/// Some commands distinguish an empty result from an error by exit code.
pub(super) fn run_with_status(
    command: &SysCommand,
    dry_run: bool,
    print_output: bool,
) -> Result<(Ran, Option<i32>)> {
    if dry_run {
        crate::ui::say(format_args!("Would run: {}", command.display()));
        return Ok((
            Ran {
                success: true,
                ..Ran::default()
            },
            None,
        ));
    }
    if cfg!(test) {
        bail!(
            "test safety guard: refusing to run `{}` during unit tests",
            command.display()
        );
    }
    if command.sudo && !sudo_allowed() {
        bail!(
            "`{}` needs sudo, but HOMEBREW_NO_SUDO is set. Unset HOMEBREW_NO_SUDO to allow it, or run the command yourself",
            command.display()
        );
    }
    let argv = command.argv();
    let mut process = Command::new(&argv[0]);
    process.args(&argv[1..]);
    if !command.sudo {
        process.envs(
            command
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    }
    process.stdin(if command.input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    if !print_output {
        process.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = process
        .spawn()
        .with_context(|| format!("start `{}`", command.display()))?;
    if let Some(input) = &command.input
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for `{}`", command.display()))?;
    let ran = Ran {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    Ok((ran, output.status.code()))
}

/// Run and fail with the command's error output when it does not succeed.
pub fn run_checked(command: &SysCommand, dry_run: bool, print_output: bool) -> Result<Ran> {
    run(command, dry_run, print_output)?.checked(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_prefix_and_quoting() {
        let mut command = SysCommand::new(
            "/usr/sbin/installer",
            &["-pkg", "/x/My App.pkg", "-target", "/"],
        )
        .sudo(true);
        command.env.push(("USER".into(), "me".into()));
        assert_eq!(
            command.display(),
            "/usr/bin/sudo -u root -E USER=me -- /usr/sbin/installer -pkg '/x/My App.pkg' -target /"
        );
    }

    #[test]
    fn never_runs_in_tests() {
        let error = run(&SysCommand::new("/usr/bin/true", &[]), false, false).unwrap_err();
        assert!(error.to_string().contains("safety guard"));
        assert!(
            run(&SysCommand::new("/usr/bin/true", &[]), true, false)
                .unwrap()
                .success
        );
    }
}
