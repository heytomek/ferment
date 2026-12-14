//! Evaluator for the subset of Ruby that Homebrew tap formulae, tap casks and
//! Brewfiles use.
//!
//! Homebrew taps ship packages as Ruby source. Ferment has no Ruby VM, so this
//! crate parses the files with a hand-written lexer and recursive-descent
//! parser and runs them with a small tree-walking interpreter. Anything outside
//! the supported subset fails with an [`Error`] that names the construct and the
//! line, never with a silently wrong result.
//!
//! The entry points are [`load_formula`], [`load_cask`] and [`load_brewfile`].
//! Formula and cask records use the same JSON shape as Homebrew's internal API
//! (`stable_version`, `raw_artifacts`, ...). Paths in those records use the
//! API placeholders `$HOMEBREW_PREFIX`, `$HOMEBREW_CELLAR` and `$APPDIR`.

mod ast;
mod brewfile;
mod cask;
mod formula;
mod fsops;
mod interp;
mod lexer;
mod parser;
mod regexp;
mod steps;
mod value;

use std::fmt;
use std::path::PathBuf;

pub use brewfile::{BrewfileEntry, load_brewfile};
pub use cask::{CaskDef, load_cask};
pub use cask::{FlightContext, run_cask_flight};
pub use formula::{FormulaDef, bottle_url, load_formula, load_formula_file};

/// Operating system of the machine that evaluates a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Macos,
    Linux,
}

/// CPU architecture of the machine that evaluates a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Arm64,
    X86_64,
}

/// The platform facts that `OS.mac?`, `Hardware::CPU.arm?`, `on_sonoma` and
/// similar predicates read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub os: Os,
    pub arch: Arch,
    /// `(major, minor)` of the running macOS, for example `(15, 1)`. `None` on
    /// Linux, or when unknown (then version checks treat macOS as the oldest).
    pub macos_version: Option<(u32, u32)>,
    pub avx2: bool,
    pub rosetta: bool,
}

/// What kind of failure an [`Error`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The file is not valid Ruby (or uses syntax the lexer does not know).
    Syntax,
    /// The file is valid Ruby but uses a construct outside the subset.
    Unsupported,
    /// The file uses a supported construct with arguments it cannot accept.
    Invalid,
    /// The file stopped itself (`odie`, `raise`, `abort`).
    Abort,
    /// A file system operation during install failed.
    Io,
    /// A command run by `system`, `safe_popen_read` or completion generation failed.
    Command,
    /// `def install` tried to run a build tool (a compiler, `make`, `go`,
    /// `./configure`, ...) while [`InstallContext::prebuilt_only`] was set.
    NeedsBuild,
}

/// An evaluation error. `Display` gives `line N: message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    /// 1-based source line; 0 when the error has no single line.
    pub line: usize,
    pub message: String,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, line: usize, message: impl Into<String>) -> Self {
        Error {
            kind,
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            f.write_str(&self.message)
        } else {
            write!(f, "line {}: {}", self.line, self.message)
        }
    }
}

impl std::error::Error for Error {}

/// A `resource "name" do ... end` of the formula, for this platform.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSpec {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    /// The explicit `version`, else the version brew reads from the URL.
    pub version: String,
    /// `using:` of the url (`:git`, ...), if any.
    pub using: Option<String>,
    /// `tag:`, `branch:` and `revision:` of a git url.
    pub tag: Option<String>,
    pub branch: Option<String>,
    pub revision: Option<String>,
    /// A construct in the block that ferment cannot stage yet (`patch`, ...);
    /// loading still works, staging the resource is refused.
    pub unsupported: Option<String>,
}

/// A resource the caller downloaded and unpacked before `def install`.
#[derive(Debug, Clone)]
pub struct StagedResource {
    pub spec: ResourceSpec,
    /// The downloaded file (`cached_download`).
    pub archive: std::path::PathBuf,
    /// The unpacked contents (a single top directory removed, as brew does).
    pub dir: std::path::PathBuf,
}

/// Where `def install` runs and where its path helpers point.
#[derive(Debug, Clone)]
pub struct InstallContext {
    /// Formula name, for example `kiss`.
    pub name: String,
    /// Formula version without revision, for example `0.0.48`.
    pub version: String,
    /// `Cellar/<name>/<version>`, created by the caller. `prefix`, `bin` and
    /// friends point inside it.
    pub keg: PathBuf,
    /// Homebrew prefix, for example `/opt/homebrew`. `etc`, `var` and `opt_*`
    /// point inside it.
    pub homebrew_prefix: PathBuf,
    pub cellar: PathBuf,
    /// Unpacked source. It is the working directory of `install`; `Dir[]` and
    /// relative paths resolve against it, and commands run in it.
    pub build_dir: PathBuf,
    /// Environment for commands that `install` runs, on top of the process
    /// environment. `ENV[...] = ...` in the formula adds to it.
    pub env: Vec<(String, String)>,
    /// Print each command before it runs.
    pub verbose: bool,
    /// Allow only commands that place prebuilt files: programs inside the
    /// keg, and a few file tools (`chmod`, `ln`, `tar`, ...) found on `PATH`
    /// or in `/usr/bin`. Any other command fails with
    /// [`ErrorKind::NeedsBuild`] before it starts, so a caller can hand
    /// source builds to Homebrew.
    pub prebuilt_only: bool,
    /// `env` is the whole environment of commands and of `ENV` (a source
    /// build's superenv): the process environment is not inherited.
    pub clean_env: bool,
    /// The formula's resources, downloaded and unpacked.
    pub resources: Vec<StagedResource>,
}

/// Compile a Ruby regular expression source with Ruby `Regexp` options
/// (1 ignore case, 2 extended, 4 multiline), as an `inreplace` step records
/// it. The error names the construct ferment cannot translate.
pub fn ruby_regex(source: &str, options: i64) -> Result<regex::Regex, String> {
    let mut flags = String::new();
    for (bit, flag) in [(1, 'i'), (2, 'x'), (4, 'm')] {
        if options & bit != 0 {
            flags.push(flag);
        }
    }
    let source = if flags.is_empty() {
        source.to_owned()
    } else {
        format!("(?{flags}){source}")
    };
    regexp::compile(&source)
        .map(|re| std::rc::Rc::try_unwrap(re).unwrap_or_else(|re| (*re).clone()))
}

/// Ruby's `sub`/`gsub` with a replacement string (`\\1`, `\\k<name>`, `\\0`).
pub fn ruby_replace(re: &regex::Regex, text: &str, replacement: &str, first_only: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in re.captures_iter(text) {
        let whole = caps.get(0).expect("group 0");
        out.push_str(&text[last..whole.start()]);
        out.push_str(&regexp::expand(replacement, &caps));
        last = whole.end();
        if first_only {
            break;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// Split the inline flag group ferment puts in front of a regex literal's
/// source (`(?im)abc`) into brew's `Regexp#source` and `Regexp#options`.
pub(crate) fn regex_source_and_options(source: &str) -> (String, i64) {
    if let Some(rest) = source.strip_prefix("(?")
        && let Some(end) = rest.find(')')
        && !rest[..end].is_empty()
        && rest[..end].chars().all(|c| matches!(c, 'i' | 'm' | 'x'))
    {
        let flags = &rest[..end];
        let options = flags
            .chars()
            .map(|c| match c {
                'i' => 1,
                'x' => 2,
                _ => 4,
            })
            .sum();
        return (rest[end + 1..].to_owned(), options);
    }
    (source.to_owned(), 0)
}

/// brew's `Metafiles.copy?`: whether a top-level file of the source is a
/// metafile (README, LICENSE, ...) that the keg keeps.
pub fn is_metafile(name: &str) -> bool {
    const LICENSES: &[&str] = &["copying", "copyright", "license", "licence"];
    const EXTENSIONS: &[&str] = &[
        ".adoc",
        ".asc",
        ".asciidoc",
        ".creole",
        ".html",
        ".markdown",
        ".md",
        ".mdown",
        ".mediawiki",
        ".mkdn",
        ".org",
        ".pod",
        ".rdoc",
        ".rst",
        ".rtf",
        ".textile",
        ".txt",
        ".wiki",
    ];
    const BASENAMES: &[&str] = &[
        "about",
        "authors",
        "changelog",
        "changes",
        "history",
        "news",
        "notes",
        "notice",
        "readme",
        "todo",
    ];
    let file = name.to_lowercase();
    let Some(first) = file.split(['.', '-']).next() else {
        return false;
    };
    if LICENSES.contains(&first) {
        return true;
    }
    let stem = match file.rfind('.').filter(|at| *at > 0) {
        Some(at) if EXTENSIONS.contains(&&file[at..]) => &file[..at],
        _ => file.as_str(),
    };
    BASENAMES.contains(&stem)
}
