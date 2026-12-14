//! End-to-end relocation of real Homebrew bottles (macOS arm64). These tests download from
//! ghcr.io or need Xcode command line tools, so they are ignored by default:
//!
//!     FERMENT_RELOC_WORK=/some/empty/dir cargo nextest run -p ferment-reloc --run-ignored only --no-capture
//!
//! `FERMENT_RELOC_WORK` (optional) is where bottles are downloaded and unpacked; without it a
//! temporary directory is used.
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::os::unix::fs::{MetadataExt, PermissionsExt};

use ferment_reloc::{KegOptions, Replacements, relocate_keg, relocate_macho_file};

/// A directory name long enough that every relocated path is longer than its placeholder
/// (`@@HOMEBREW_CELLAR@@` is 19 bytes), so load commands must grow into the header padding.
const LONG: &str = "a-deliberately-long-prefix-directory-to-force-load-command-growth";

fn work_dir(test: &str) -> (Option<tempfile::TempDir>, PathBuf) {
    match std::env::var_os("FERMENT_RELOC_WORK") {
        Some(dir) => {
            let dir = PathBuf::from(dir).join(test);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            (None, dir)
        }
        None => {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().to_path_buf();
            (Some(tmp), dir)
        }
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

/// Downloads a bottle blob by digest (verified) and unpacks it into `<prefix>/Cellar`.
fn pour(work: &Path, name: &str, version: &str, sha256: &str) -> (PathBuf, PathBuf) {
    let archive = work.join(format!("{name}.tar.gz"));
    run(Command::new("curl")
        .args(["-sfL", "-H", "Authorization: Bearer QQ==", "-o"])
        .arg(&archive)
        .arg(format!(
            "https://ghcr.io/v2/homebrew/core/{name}/blobs/sha256:{sha256}"
        )));
    let sum = run(Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(&archive));
    assert!(
        sum.starts_with(sha256),
        "checksum mismatch for {name}: {sum}"
    );
    let prefix = work.join(LONG).join("p");
    fs::create_dir_all(prefix.join("Cellar")).unwrap();
    run(Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(prefix.join("Cellar")));
    (
        prefix.clone(),
        prefix.join("Cellar").join(name).join(version),
    )
}

fn files_in(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files_in(&entry.path(), out);
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
}

fn relocate(prefix: &Path, keg: &Path) -> ferment_reloc::KegReport {
    let p = prefix.to_str().unwrap();
    let repl = Replacements::new(vec![
        ("@@HOMEBREW_PREFIX@@".into(), p.into()),
        ("@@HOMEBREW_CELLAR@@".into(), format!("{p}/Cellar")),
        ("@@HOMEBREW_REPOSITORY@@".into(), p.into()),
        ("@@HOMEBREW_LIBRARY@@".into(), format!("{p}/Library")),
    ]);
    let mut files = Vec::new();
    files_in(keg, &mut files);
    let opts = KegOptions {
        prefix: prefix.into(),
        sign: true,
        ..KegOptions::default()
    };
    let report = relocate_keg(keg, &files, &repl, &opts).unwrap();
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let again = relocate_keg(keg, &files, &repl, &opts).unwrap();
    assert!(
        again.changed_files.is_empty(),
        "second run changed {:?}",
        again.changed_files
    );
    report
}

fn assert_linkage(prefix: &Path, binary: &Path) {
    let linkage = run(Command::new("otool").arg("-L").arg(binary));
    let commands = run(Command::new("otool").arg("-l").arg(binary));
    println!("{linkage}");
    assert!(linkage.contains(prefix.to_str().unwrap()), "{linkage}");
    assert!(
        !linkage.contains("@@HOMEBREW") && !commands.contains("@@HOMEBREW"),
        "{commands}"
    );
    run(Command::new("/usr/bin/codesign")
        .arg("--verify")
        .arg("--strict")
        .arg(binary));
}

#[test]
#[ignore = "downloads the xz bottle from ghcr.io"]
fn xz_bottle_runs_after_relocation() {
    let (_tmp, work) = work_dir("xz");
    let (prefix, keg) = pour(
        &work,
        "xz",
        "5.8.5",
        "39fe47cad9e769942d14213adb4a58823a6b71670563a2a4b3d1434f315e222f",
    );
    let report = relocate(&prefix, &keg);
    println!(
        "changed {} files, signed {}",
        report.changed_files.len(),
        report.signed
    );
    assert!(report.changed_files.contains(&PathBuf::from("bin/xz")));
    assert!(report.signed >= 2);
    assert_linkage(&prefix, &keg.join("bin/xz"));
    assert_linkage(&prefix, &keg.join("lib/liblzma.5.dylib"));
    let version = run(Command::new(keg.join("bin/xz")).arg("--version"));
    println!("{version}");
    assert!(version.contains("xz (XZ Utils) 5.8.5"), "{version}");
    let pc = fs::read_to_string(keg.join("lib/pkgconfig/liblzma.pc")).unwrap();
    assert!(
        pc.contains(prefix.to_str().unwrap()) && !pc.contains("@@"),
        "{pc}"
    );
}

#[test]
#[ignore = "downloads the pcre2 bottle from ghcr.io"]
fn pcre2_bottle_runs_after_relocation() {
    let (_tmp, work) = work_dir("pcre2");
    let (prefix, keg) = pour(
        &work,
        "pcre2",
        "10.49",
        "5cac44323243138490ca74a2499fd347fa836df6b5fffa789944be12110e91ff",
    );
    let report = relocate(&prefix, &keg);
    assert!(report.signed >= 4, "signed {}", report.signed);
    assert_linkage(&prefix, &keg.join("bin/pcre2grep"));
    assert_linkage(&prefix, &keg.join("lib/libpcre2-8.0.dylib"));
    let version = run(Command::new(keg.join("bin/pcre2grep")).arg("--version"));
    println!("{version}");
    assert!(version.contains("10.49"), "{version}");
}

#[test]
#[ignore = "needs the Xcode command line tools (cc, install_name_tool)"]
fn header_padding_limit_falls_back_to_install_name_tool() {
    let (_tmp, work) = work_dir("headerpad");
    let lib = work.join("libt.dylib");
    fs::write(work.join("t.c"), "int f(void) { return 42; }\n").unwrap();
    // -headerpad 0 still leaves 32 bytes for the code signature.
    run(Command::new("cc")
        .args([
            "-dynamiclib",
            "-Wl,-headerpad,0",
            "-Wl,-install_name,@@HOMEBREW_PREFIX@@/lib/libt.dylib",
            "-o",
        ])
        .arg(&lib)
        .arg(work.join("t.c")));
    let tight = work.join("libtight.dylib");
    fs::copy(&lib, &tight).unwrap();
    let repl =
        |prefix: &str| Replacements::new(vec![("@@HOMEBREW_PREFIX@@".into(), prefix.into())]);

    // A hard-linked, read-only dylib in a keg: 16 more bytes fit in the 32 bytes of padding,
    // so it grows natively, is signed once, and both names keep sharing the signed inode.
    let keg = work.join("keg");
    fs::create_dir_all(keg.join("lib")).unwrap();
    fs::copy(&lib, keg.join("lib/libt.dylib")).unwrap();
    fs::hard_link(keg.join("lib/libt.dylib"), keg.join("lib/libt.1.dylib")).unwrap();
    fs::set_permissions(keg.join("lib/libt.dylib"), PermissionsExt::from_mode(0o444)).unwrap();
    let names = [
        PathBuf::from("lib/libt.dylib"),
        PathBuf::from("lib/libt.1.dylib"),
    ];
    let opts = KegOptions {
        sign: true,
        ..KegOptions::default()
    };
    let report = relocate_keg(
        &keg,
        &names,
        &repl("/a-forty-byte-prefix-that-grows-by-16-b"),
        &opts,
    )
    .unwrap();
    assert_eq!(report.signed, 1);
    assert_eq!(
        report.changed_files,
        [
            PathBuf::from("lib/libt.1.dylib"),
            PathBuf::from("lib/libt.dylib")
        ]
    );
    let inode = |name: &str| fs::metadata(keg.join(name)).unwrap().ino();
    assert_eq!(inode("lib/libt.dylib"), inode("lib/libt.1.dylib"));
    for name in &names {
        run(Command::new("/usr/bin/codesign")
            .arg("--verify")
            .arg(keg.join(name)));
    }
    let id = run(Command::new("otool")
        .arg("-D")
        .arg(keg.join("lib/libt.dylib")));
    assert!(
        id.contains("/a-forty-byte-prefix-that-grows-by-16-b/lib/libt.dylib"),
        "{id}"
    );

    // Far too long: native growth refuses, install_name_tool hits the same limit.
    let long = format!("/{}", "x".repeat(150));
    let err = relocate_macho_file(&tight, &repl(&long)).unwrap_err();
    println!("{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("install_name_tool") && msg.contains("headerpad"),
        "{msg}"
    );
}
