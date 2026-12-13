//! Loads every formula and cask in the local Homebrew taps for macOS arm64
//! and Linux x86_64, and runs each `def install` against placeholder files.
//! Run with `cargo test -p ferment-rb -- --ignored --nocapture`.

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
