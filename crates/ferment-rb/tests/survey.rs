//! Loads every formula and cask in the local Homebrew taps for macOS arm64
//! and Linux x86_64, and runs each `def install` against placeholder files.
//! Run with `cargo nextest run -p ferment-rb --run-ignored only --no-capture`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, install_context, linux_x86, mac_arm, write_script};
use ferment_rb::{ErrorKind, FormulaDef, Host, load_cask, load_formula};

const TAPS: &str = "/opt/homebrew/Library/Taps";

fn rb_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() && recursive {
            rb_files(&p, true, out);
        } else if p.extension().is_some_and(|e| e == "rb") {
            out.push(p);
        }
    }
}

/// Formula and cask files by Homebrew's tap layout: `Formula/` (or
/// `HomebrewFormula/`, else the tap root) and `Casks/`.
fn tap_files() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut formulae, mut casks) = (Vec::new(), Vec::new());
    let Ok(users) = fs::read_dir(TAPS) else {
        return (formulae, casks);
    };
    let mut taps: Vec<PathBuf> = users
        .filter_map(Result::ok)
        .flat_map(|u| {
            fs::read_dir(u.path())
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|r| r.path())
        })
        .collect();
    taps.sort();
    for tap in taps {
        if tap.join("Formula").is_dir() {
            rb_files(&tap.join("Formula"), true, &mut formulae);
        } else if tap.join("HomebrewFormula").is_dir() {
            rb_files(&tap.join("HomebrewFormula"), true, &mut formulae);
        } else {
            rb_files(&tap, false, &mut formulae);
        }
        rb_files(&tap.join("Casks"), true, &mut casks);
    }
    (formulae, casks)
}

/// Run `def install` in a temporary prefix. Missing sources named in the
/// error are created as placeholder scripts and the install is retried.
fn dry_run(def: &FormulaDef, name: &str) -> Result<(), String> {
    let base = name.split('@').next().unwrap_or(name).to_string();
    let mut placeholders = vec![base];
    for _ in 0..12 {
        let tmp = TempDir::new("survey");
        let version = def.version().unwrap_or("1.0").to_string();
        let ctx = install_context(&tmp.0, name, &version);
        for p in &placeholders {
            write_script(&ctx.build_dir.join(p));
        }
        match def.run_install(&ctx) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind == ErrorKind::Io
                    && (e.message.starts_with("cannot install `")
                        || e.message.starts_with("inreplace cannot read `")) =>
            {
                let missing = e.message.split('`').nth(1).unwrap_or("").to_string();
                if missing.is_empty() || placeholders.contains(&missing) {
                    return Err(e.to_string());
                }
                placeholders.push(missing);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("too many missing files".into())
}

#[test]
#[ignore = "reads /opt/homebrew/Library/Taps; run with --ignored"]
fn survey_local_taps() {
    let (formulae, casks) = tap_files();
    if formulae.is_empty() && casks.is_empty() {
        eprintln!("no local taps under {TAPS}");
        return;
    }
    let hosts: [(&str, Host); 2] = [("macos-arm64", mac_arm()), ("linux-x86_64", linux_x86())];
    let mut failures = Vec::new();
    for (label, host) in &hosts {
        let (mut loaded, mut installed, mut no_install, mut casks_ok) = (0, 0, 0, 0);
        let sources: Vec<(String, String)> = formulae
            .iter()
            .map(|f| {
                (
                    f.file_stem().unwrap().to_string_lossy().to_string(),
                    fs::read_to_string(f).unwrap(),
                )
            })
            .collect();
        let started = std::time::Instant::now();
        for (name, src) in &sources {
            let _ = load_formula(src, name, host);
        }
        let load_time = started.elapsed();
        let started = std::time::Instant::now();
        for f in &formulae {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            let src = fs::read_to_string(f).unwrap();
            match load_formula(&src, &name, host) {
                Ok(def) => {
                    loaded += 1;
                    if !def.has_install() {
                        no_install += 1;
                        continue;
                    }
                    match dry_run(&def, &name) {
                        Ok(()) => installed += 1,
                        Err(e) => failures.push(format!("{label} install {}: {e}", f.display())),
                    }
                }
                Err(e) => failures.push(format!("{label} load {}: {e}", f.display())),
            }
        }
        for c in &casks {
            let token = c.file_stem().unwrap().to_string_lossy().to_string();
            let src = fs::read_to_string(c).unwrap();
            match load_cask(&src, &token, host) {
                Ok(_) => casks_ok += 1,
                Err(e) => failures.push(format!("{label} cask {}: {e}", c.display())),
            }
        }
        eprintln!(
            "{label}: formulae loaded {loaded}/{}, installs ran {installed} (no install for this platform: {no_install}), casks loaded {casks_ok}/{}; loading all formulae took {load_time:?}, everything {:?}",
            formulae.len(),
            casks.len(),
            started.elapsed()
        );
    }
    for f in &failures {
        eprintln!("FAIL {f}");
    }
    assert!(failures.is_empty(), "{} failures", failures.len());
}

/// Loads every formula and cask of a corpus of cloned taps (one directory per
/// tap under `FERMENT_TAP_CORPUS`) for macOS arm64 and Linux x86_64. Load only:
/// no `def install` runs, so no command of an untrusted tap is executed.
/// Prints failures grouped by message, most frequent first.
#[test]
#[ignore = "needs FERMENT_TAP_CORPUS; run with --ignored"]
fn survey_tap_corpus() {
    let Some(root) = std::env::var_os("FERMENT_TAP_CORPUS") else {
        eprintln!("set FERMENT_TAP_CORPUS to a directory of cloned taps");
        return;
    };
    let mut taps: Vec<PathBuf> = fs::read_dir(&root)
        .expect("read FERMENT_TAP_CORPUS")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    taps.sort();
    let (mut formulae, mut casks) = (Vec::new(), Vec::new());
    for tap in &taps {
        if tap.join("Formula").is_dir() {
            rb_files(&tap.join("Formula"), true, &mut formulae);
        } else if tap.join("HomebrewFormula").is_dir() {
            rb_files(&tap.join("HomebrewFormula"), true, &mut formulae);
        } else {
            rb_files(tap, false, &mut formulae);
        }
        rb_files(&tap.join("Casks"), true, &mut casks);
    }
    let only = std::env::var("SURVEY_ONLY").unwrap_or_default();
    let hosts: [(&str, Host); 2] = [("macos-arm64", mac_arm()), ("linux-x86_64", linux_x86())];
    let mut groups: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (label, host) in &hosts {
        let (mut ok, mut casks_ok, mut no_install) = (0, 0, 0);
        let (mut bottled, mut binary, mut source) = (0, 0, 0);
        // Per tap: (formulae, loaded).
        let mut per_tap: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        for f in &formulae {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            let Ok(src) = fs::read_to_string(f) else {
                continue;
            };
            let tap = f
                .strip_prefix(&root)
                .ok()
                .and_then(|p| p.components().next())
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .unwrap_or_default();
            let tap_root = Path::new(&root).join(&tap);
            let entry = per_tap.entry(tap).or_default();
            entry.0 += 1;
            match ferment_rb::load_formula_file(&src, f, &tap_root, &name, host) {
                Ok(def) => {
                    ok += 1;
                    entry.1 += 1;
                    no_install += usize::from(!def.has_install());
                    let record = def.to_api_record();
                    let build_deps = record["stable_dependencies"]
                        .as_array()
                        .is_some_and(|deps| deps.iter().any(|d| d.to_string().contains(":build")));
                    let builds = build_deps
                        || !def.resources().is_empty()
                        || BUILD_WORDS.iter().any(|w| src.contains(w));
                    if record.get("bottle_checksum").is_some() {
                        bottled += 1;
                    } else if builds {
                        source += 1;
                    } else {
                        binary += 1;
                    }
                }
                Err(e) => groups
                    .entry(normalize(&e.message))
                    .or_default()
                    .push(format!("{label} {}:{}", f.display(), e.line)),
            }
        }
        for c in &casks {
            let token = c.file_stem().unwrap().to_string_lossy().to_string();
            let Ok(src) = fs::read_to_string(c) else {
                continue;
            };
            match load_cask(&src, &token, host) {
                Ok(_) => casks_ok += 1,
                Err(e) => groups
                    .entry(format!("cask: {}", normalize(&e.message)))
                    .or_default()
                    .push(format!("{label} {}:{}", c.display(), e.line)),
            }
        }
        let complete = per_tap.values().filter(|(n, l)| n == l).count();
        eprintln!(
            "{label}: formulae loaded {ok}/{} (no install: {no_install}; bottle {bottled}, binary {binary}, source build {source}), casks loaded {casks_ok}/{}; taps fully loaded {complete}/{}",
            formulae.len(),
            casks.len(),
            per_tap.len()
        );
    }
    // Rank by the number of taps a failure affects, then by files.
    let tap_of = |entry: &String| -> String {
        let path = entry.split_once(' ').map_or("", |(_, p)| p);
        Path::new(path)
            .strip_prefix(&root)
            .ok()
            .and_then(|p| p.components().next())
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .unwrap_or_default()
    };
    let mut sorted: Vec<_> = groups
        .into_iter()
        .map(|(message, files)| {
            let taps: std::collections::BTreeSet<String> = files.iter().map(tap_of).collect();
            (message, files, taps)
        })
        .collect();
    sorted.sort_by_key(|(_, files, taps)| std::cmp::Reverse((taps.len(), files.len())));
    for (message, files, taps) in &sorted {
        if !only.is_empty() && !message.contains(&only) {
            continue;
        }
        eprintln!("{:4} taps {:5} files  {message}", taps.len(), files.len());
        for f in files.iter().take(if only.is_empty() { 2 } else { 20 }) {
            eprintln!("        {f}");
        }
    }
}

/// Source text that marks a formula as a source build (compilers, build
/// systems, language package managers).
const BUILD_WORDS: &[&str] = &[
    "std_cmake_args",
    "std_configure_args",
    "std_cargo_args",
    "std_go_args",
    "std_meson_args",
    "std_pip_args",
    "std_npm_args",
    "\"./configure\"",
    "\"make\"",
    "\"cmake\"",
    "\"meson\"",
    "\"ninja\"",
    "\"go\", \"build\"",
    "\"cargo\"",
    "\"npm\"",
    "\"pip",
    "virtualenv_",
    "\"python",
    "\"autoreconf\"",
    "\"./bootstrap",
    "\"./autogen.sh\"",
    "\"scons\"",
    "\"xcodebuild\"",
    "\"swift\", \"build\"",
    "ENV.cxx11",
    "ENV.deparallelize",
    "\"mvn\"",
    "\"gradle",
    "\"ant\"",
    "\"dotnet\"",
    "\"rake\"",
    "\"gem\"",
    "\"stack\"",
    "\"cabal\"",
];

/// Error message with quoted names replaced, so similar errors group together.
fn normalize(message: &str) -> String {
    let first = message.lines().next().unwrap_or("");
    let mut out = String::new();
    for (i, part) in first.split('`').enumerate() {
        if i % 2 == 1 && part.len() > 40 {
            out.push_str("`…`");
        } else if i % 2 == 1 {
            out.push('`');
            out.push_str(part);
            out.push('`');
        } else {
            out.push_str(part);
        }
    }
    out.chars().take(160).collect()
}
