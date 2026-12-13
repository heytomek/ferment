//! Ad-hoc code signing of modified Mach-O files with `/usr/bin/codesign`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rayon::prelude::*;

/// Files per `codesign` process.
const BATCH: usize = 32;

/// Ad-hoc signs `paths` like Homebrew does after relocation:
/// `codesign --sign - --force --preserve-metadata=entitlements,requirements,flags,runtime`.
///
/// Files are signed in batches of 32 per process, batches in parallel. When a batch fails its
/// files are signed one by one; a file that still fails is copied to a new inode (works around
/// a codesign caching bug) and signed again. Does nothing on operating systems other than
/// macOS, where no signature is required.
pub fn codesign_adhoc(paths: &[PathBuf]) -> io::Result<()> {
    if !cfg!(target_os = "macos") || paths.is_empty() {
        return Ok(());
    }
    let codesign = |files: &[PathBuf]| -> io::Result<Output> {
        Command::new("/usr/bin/codesign")
            .args(["--sign", "-", "--force", "--preserve-metadata=entitlements,requirements,flags,runtime"])
            .args(files)
            .output()
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("could not run /usr/bin/codesign: {e}. It ships with macOS; check that /usr/bin is intact"),
                )
            })
    };
    paths.par_chunks(BATCH).try_for_each(|batch| {
        if codesign(batch)?.status.success() {
            return Ok(());
        }
        for path in batch {
            if codesign(std::slice::from_ref(path))?.status.success() {
                continue;
            }
            // Stream the copy: the file can be hundreds of megabytes.
            let mut original = fs::File::open(path)?;
            crate::atomic_write(path, |copy| io::copy(&mut original, copy).map(|_| true))?;
            let retry = codesign(std::slice::from_ref(path))?;
            if !retry.status.success() {
                return Err(io::Error::other(format!(
                    "codesign could not ad-hoc sign {}: {}. The file must be a valid Mach-O image in a \
                     writable directory; re-download the bottle if the file is damaged",
                    path.display(),
                    String::from_utf8_lossy(&retry.stderr).trim()
                )));
            }
        }
        Ok(())
    })
}

/// Intel macOS: true when `codesign --verify` reports an invalid signature (Homebrew only
/// re-signs those there).
pub(crate) fn signature_invalid(path: &Path) -> bool {
    Command::new("/usr/bin/codesign")
        .arg("--verify")
        .arg(path)
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stderr)
                .to_lowercase()
                .contains("invalid signature")
        })
}
