//! ferment must never run brew: brew is needed only to install ferment.
//! This scans the product sources for ways to start a `brew` process.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn product_code_never_runs_brew() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for krate in ["ferment", "ferment-core", "ferment-rb", "ferment-reloc"] {
        sources(&crates.join(krate).join("src"), &mut files);
    }
    let forbidden = [
        "join(\"bin/brew\")",
        "Command::new(\"brew\")",
        "Command::new(brew",
        "Command::new(&brew",
        "real_brew",
        "Library/Homebrew/brew.sh",
    ];
    let mut hits = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for (number, line) in text.lines().enumerate() {
            if forbidden.iter().any(|pattern| line.contains(pattern)) {
                hits.push(format!(
                    "{}:{}: {}",
                    file.display(),
                    number + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "product code may not run brew:\n{}",
        hits.join("\n")
    );
}
