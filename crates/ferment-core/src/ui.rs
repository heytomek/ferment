//! Homebrew-style terminal output: `==>` headings, `Warning:` and `Error:`.

use std::io::{IsTerminal as _, Write as _};
use std::sync::OnceLock;

fn color_enabled(stream_is_tty: bool) -> bool {
    static FORCED: OnceLock<Option<bool>> = OnceLock::new();
    let forced = *FORCED.get_or_init(|| {
        if std::env::var_os("HOMEBREW_NO_COLOR").is_some() || std::env::var_os("NO_COLOR").is_some()
        {
            Some(false)
        } else if std::env::var_os("HOMEBREW_COLOR").is_some() {
            Some(true)
        } else {
            None
        }
    });
    forced.unwrap_or(stream_is_tty)
}

pub fn stdout_color() -> bool {
    color_enabled(std::io::stdout().is_terminal())
}

pub fn stderr_color() -> bool {
    color_enabled(std::io::stderr().is_terminal())
}

pub fn emoji() -> bool {
    std::env::var_os("HOMEBREW_NO_EMOJI").is_none()
}

/// A line on standard output that never panics: with `panic = "abort"`, a
/// `println!` to a closed pipe (`fm uninstall x | head -1`) would stop an
/// install or uninstall halfway.
pub fn say(text: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stdout().lock(), "{text}");
}

/// [`say`] without the line break.
pub fn put(text: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_fmt(text);
    let _ = out.flush();
}

/// `==> title` in bold blue arrows, on standard output.
pub fn ohai(title: &str) {
    let mut out = std::io::stdout().lock();
    let _ = if stdout_color() {
        writeln!(out, "\x1b[34m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

/// `==> title` on standard error, for commands whose standard output
/// belongs to another program (`fm exec`).
pub fn ohai_stderr(title: &str) {
    let mut out = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(out, "\x1b[34m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

/// `==> title` in bold green arrows, used for successful completion.
pub fn oh1(title: &str) {
    let mut out = std::io::stdout().lock();
    let _ = if stdout_color() {
        writeln!(out, "\x1b[32m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

pub fn warn(message: &str) {
    let mut err = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(err, "\x1b[4;33mWarning\x1b[0m: {message}")
    } else {
        writeln!(err, "Warning: {message}")
    };
}

pub fn error(message: &str) {
    let mut err = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(err, "\x1b[4;31mError\x1b[0m: {message}")
    } else {
        writeln!(err, "Error: {message}")
    };
}

/// Format a byte count the way Homebrew's `disk_usage_readable` does.
pub fn human_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= 1_073_741_824 {
        (bytes as f64 / 1_073_741_824.0, "GB")
    } else if bytes >= 1_048_576 {
        (bytes as f64 / 1_048_576.0, "MB")
    } else if bytes >= 1024 {
        (bytes as f64 / 1024.0, "KB")
    } else {
        return format!("{bytes}B");
    };
    let rounded = (value * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{}{unit}", rounded as u64)
    } else {
        format!("{rounded:.1}{unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::human_size;

    #[test]
    fn human_size_matches_homebrew_rounding() {
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(4 * 1024 * 1024 + 500 * 1024), "4.5MB");
        assert_eq!(human_size(2 * 1024), "2KB");
    }
}
