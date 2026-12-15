//! brew-style argument parsing: flags may appear anywhere, `--name=value`
//! and `--name value` are both accepted, and every command declares the
//! flags it knows so an unknown flag fails like brew does.

use anyhow::{Result, bail};

pub struct Args {
    pub command: String,
    items: Vec<Option<String>>,
    /// Arguments after `--`, or after the program name of `exec`, `x` and
    /// `run`: passed on untouched, never read as flags.
    verbatim: Vec<String>,
    pub verbose: bool,
    pub debug: bool,
    pub quiet: bool,
    pub help: bool,
    /// `--agent` or `FERMENT_AGENT`: one JSON envelope on stdout.
    pub agent: bool,
}

impl Args {
    /// Split `argv` (without the program name) into the command and the rest,
    /// pulling out the global flags `-v/--verbose`, `-d/--debug`, `-q/--quiet`
    /// and `-h/--help`.
    pub fn parse(argv: Vec<String>) -> Args {
        let mut args = Args {
            command: String::new(),
            items: Vec::with_capacity(argv.len()),
            verbatim: Vec::new(),
            verbose: std::env::var_os("HOMEBREW_VERBOSE").is_some(),
            debug: std::env::var_os("HOMEBREW_DEBUG").is_some(),
            quiet: false,
            help: false,
            agent: std::env::var("FERMENT_AGENT").is_ok_and(|value| {
                !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "" | "0" | "n" | "no" | "f" | "false" | "off"
                )
            }),
        };
        let mut rest_is_named = false;
        for arg in argv {
            if rest_is_named {
                args.verbatim.push(arg);
                continue;
            }
            // `fm exec [--formulae=x] program args...`: the program's own
            // arguments start at its name.
            if matches!(args.command.as_str(), "exec" | "x" | "run") && !arg.starts_with('-') {
                args.verbatim.push(arg);
                rest_is_named = true;
                continue;
            }
            match arg.as_str() {
                "--" => rest_is_named = true,
                "--verbose" => args.verbose = true,
                "--debug" => args.debug = true,
                "--quiet" => args.quiet = true,
                "--agent" => args.agent = true,
                "--help" | "-h" => args.help = true,
                "-v" if !args.command.is_empty() => args.verbose = true,
                "-d" if !args.command.is_empty() => args.debug = true,
                "-q" if !args.command.is_empty() => args.quiet = true,
                _ if args.command.is_empty()
                    && !(arg.starts_with('-') && arg.len() > 1 && !is_command_flag(&arg)) =>
                {
                    args.command = arg;
                }
                _ => args.items.push(Some(arg)),
            }
        }
        args
    }

    /// Add an argument as if it had been typed, such as `--json=v2` for
    /// agent mode.
    pub fn push(&mut self, arg: &str) {
        self.items.push(Some(arg.to_owned()));
    }

    /// Whether a flag (or `--flag=value`) was given, without consuming it.
    pub fn has(&self, name: &str) -> bool {
        let prefix = format!("{name}=");
        self.items
            .iter()
            .flatten()
            .any(|item| item == name || item.starts_with(&prefix))
    }

    /// The first argument that is not a flag, without consuming it.
    pub fn first_named(&self) -> Option<&str> {
        self.items
            .iter()
            .flatten()
            .find(|item| !item.starts_with('-'))
            .map(String::as_str)
    }

    /// Consume a boolean flag given by any of `names` (`--force`, `-f`).
    /// Combined short flags such as `-nv` are not used by brew commands.
    pub fn flag(&mut self, names: &[&str]) -> bool {
        let mut found = false;
        for item in &mut self.items {
            if let Some(text) = item
                && names.contains(&text.as_str())
            {
                *item = None;
                found = true;
            }
        }
        found
    }

    /// Consume `--name=value` or `--name value`; the last one wins.
    pub fn value(&mut self, name: &str) -> Option<String> {
        let mut found = None;
        let prefix = format!("{name}=");
        let mut index = 0;
        while index < self.items.len() {
            match self.items[index].as_deref() {
                Some(text) if text.starts_with(&prefix) => {
                    found = Some(text[prefix.len()..].to_owned());
                    self.items[index] = None;
                }
                Some(text) if text == name => {
                    self.items[index] = None;
                    if let Some(next) = self.items.get_mut(index + 1)
                        && let Some(value) = next.take()
                    {
                        found = Some(value);
                        index += 1;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        found
    }

    /// The named (non-flag) arguments left after every known flag was
    /// consumed. A leftover flag is an error with brew's wording.
    pub fn named(&mut self) -> Result<Vec<String>> {
        let mut named = Vec::new();
        for item in self.items.drain(..).flatten() {
            if item.starts_with('-') && item.len() > 1 {
                bail!(
                    "Invalid usage: invalid option: {item}\nRun `fm {} --help` to see the options this command accepts",
                    self.command
                );
            }
            named.push(item);
        }
        named.append(&mut self.verbatim);
        Ok(named)
    }
}

/// Global flags that brew treats as commands.
fn is_command_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--prefix"
            | "--cellar"
            | "--cache"
            | "--caskroom"
            | "--repository"
            | "--repo"
            | "--taps"
            | "--env"
            | "--version"
            | "--config"
            | "-v"
            | "-S"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Args {
        Args::parse(text.split_whitespace().map(str::to_owned).collect())
    }

    #[test]
    fn flags_anywhere_and_values() {
        let mut args = parse("install --cask -v firefox --appdir=/x");
        assert_eq!(args.command, "install");
        assert!(args.verbose);
        assert!(args.flag(&["--cask"]));
        assert_eq!(args.value("--appdir").as_deref(), Some("/x"));
        assert_eq!(args.named().unwrap(), ["firefox"]);
    }

    #[test]
    fn unknown_flag_is_an_error() {
        let mut args = parse("list --bogus");
        assert!(args.named().is_err());
    }

    #[test]
    fn command_flags() {
        assert_eq!(parse("--prefix wget").command, "--prefix");
        assert_eq!(parse("-v").command, "-v");
        assert_eq!(parse("-S foo").command, "-S");
    }
}
