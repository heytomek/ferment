//! Relocates an unpacked keg in place, for manual checks:
//!
//!     cargo run -p ferment-reloc --example relocate -- <keg> <prefix> [--sign]
//!
//! The keg is `<anything>/Cellar/<name>/<version>`; `<prefix>` is the Homebrew prefix the
//! placeholders are replaced with (it need not be the keg's real location).

use std::path::{Path, PathBuf};
use std::time::Instant;

use ferment_reloc::{KegOptions, Replacements, relocate_keg};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [keg, prefix, rest @ ..] = args.as_slice() else {
        eprintln!(
            "usage: relocate <keg> <prefix> [--sign]   (got {} arguments)",
            args.len()
        );
        std::process::exit(2);
    };
    let repl = Replacements::new(vec![
        ("@@HOMEBREW_PREFIX@@".into(), prefix.clone()),
        ("@@HOMEBREW_CELLAR@@".into(), format!("{prefix}/Cellar")),
        ("@@HOMEBREW_REPOSITORY@@".into(), prefix.clone()),
        ("@@HOMEBREW_LIBRARY@@".into(), format!("{prefix}/Library")),
    ]);
    let mut files = Vec::new();
    let mut dirs = vec![PathBuf::from(keg)];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    let opts = KegOptions {
        prefix: prefix.into(),
        sign: rest.iter().any(|a| a == "--sign"),
        ..KegOptions::default()
    };
    let start = Instant::now();
    let report = relocate_keg(Path::new(keg), &files, &repl, &opts)?;
    println!(
        "{} candidate files, {} changed, {} signed, {} skipped in {:?}",
        files.len(),
        report.changed_files.len(),
        report.signed,
        report.skipped.len(),
        start.elapsed()
    );
    for file in &report.changed_files {
        println!("  changed {}", file.display());
    }
    for (file, reason) in &report.skipped {
        println!("  skipped {}: {reason}", file.display());
    }
    Ok(())
}
