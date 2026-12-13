//! Same-length build-prefix patching in binaries (Homebrew `relocate_build_prefix`).

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;

use memchr::memmem;

use crate::FileKind;

/// Longest NUL-delimited chunk that is treated as a C string (Homebrew's
/// `MAX_C_STRING_BYTESIZE`): longer runs are length-prefixed data such as V8 snapshots.
const MAX_C_STRING: usize = 16_384;

/// Fails when `new` is longer than `old`: a C string inside a binary cannot grow.
pub(crate) fn check_lengths(old: &str, new: &str) -> io::Result<()> {
    if new.len() > old.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "cannot relocate build prefix {old} ({} bytes) to the longer prefix {new} ({} bytes): \
                 paths inside binaries can only be replaced by paths of equal or shorter length. \
                 Install into a prefix of at most {} bytes, or build the formula from source",
                old.len(),
                new.len(),
                old.len()
            ),
        ));
    }
    Ok(())
}

/// Replaces the build prefix `old` with `new` inside a binary file without changing its size.
///
/// Only NUL-delimited chunks that look like C strings (valid UTF-8, at most 16 KiB, no control
/// characters other than tab, newline and carriage return) are touched. In such a chunk, `old`
/// followed by `/`, `:` or the chunk end becomes `new` padded with `/` to the old length; if
/// `old` still occurs after that, every occurrence is replaced and the chunk is NUL-padded.
/// Text files (no NUL in the first 8 KiB, or a `#!` script) are left alone and return
/// `false`. Only the changed byte ranges are written.
pub fn patch_build_prefix(path: &Path, old: &str, new: &str) -> io::Result<bool> {
    check_lengths(old, new)?;
    if old.is_empty() || old == new {
        return Ok(false);
    }
    let original = fs::read(path)?;
    if matches!(
        crate::classify(&original[..original.len().min(crate::HEAD_LEN)]),
        FileKind::Text | FileKind::Other
    ) {
        return Ok(false);
    }
    let (old, new) = (old.as_bytes(), new.as_bytes());
    let finder = memmem::Finder::new(old);
    let mut data = original.clone();
    let mut pos = 0;
    while let Some(found) = finder.find(&data[pos..]) {
        let at = pos + found;
        let start = memchr::memrchr(0, &data[..at]).map_or(0, |i| i + 1);
        let end = memchr::memchr(0, &data[at..]).map_or(data.len(), |i| at + i);
        pos = end;
        let chunk = &data[start..end];
        let is_c_string = chunk.len() <= MAX_C_STRING
            && std::str::from_utf8(chunk).is_ok_and(|s| {
                s.chars()
                    .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
            });
        if !is_c_string {
            continue;
        }
        let mut padded = Vec::with_capacity(chunk.len());
        let mut last = 0;
        for hit in finder.find_iter(chunk) {
            let boundary = chunk
                .get(hit + old.len())
                .is_none_or(|b| matches!(b, b'/' | b':'));
            if boundary {
                padded.extend_from_slice(&chunk[last..hit]);
                padded.extend_from_slice(new);
                padded.resize(padded.len() + old.len() - new.len(), b'/');
                last = hit + old.len();
            }
        }
        padded.extend_from_slice(&chunk[last..]);
        let replacement = if finder.find(&padded).is_none() {
            padded
        } else {
            // Perl stores compiled-in path lengths: NUL padding keeps the string valid.
            let mut all = Vec::with_capacity(chunk.len());
            let mut last = 0;
            for hit in finder.find_iter(chunk) {
                all.extend_from_slice(&chunk[last..hit]);
                all.extend_from_slice(new);
                last = hit + old.len();
            }
            all.extend_from_slice(&chunk[last..]);
            all.resize(chunk.len(), 0);
            all
        };
        data[start..end].copy_from_slice(&replacement);
    }
    if data == original {
        return Ok(false);
    }
    crate::with_writable(path, || {
        let file = OpenOptions::new().write(true).open(path)?;
        crate::write_changed(&file, 0, &original, &data)
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(content: &[u8], old: &str, new: &str) -> (bool, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        fs::write(&path, content).unwrap();
        let changed = patch_build_prefix(&path, old, new).unwrap();
        (changed, fs::read(&path).unwrap())
    }

    #[test]
    fn pads_with_slashes_at_path_boundaries() {
        let input = b"\0\0/home/linuxbrew/.linuxbrew/lib\0/home/linuxbrew/.linuxbrew:x\0/home/linuxbrew/.linuxbrew\0";
        let (changed, out) = patch(input, "/home/linuxbrew/.linuxbrew", "/opt/short");
        assert!(changed);
        assert_eq!(out.len(), input.len());
        assert_eq!(
            out,
            b"\0\0/opt/short/////////////////lib\0/opt/short////////////////:x\0/opt/short////////////////\0"
                .as_slice()
        );
    }

    #[test]
    fn nul_pads_when_prefix_is_not_a_path_boundary() {
        let (changed, out) = patch(b"\0x/opt/homebrewfoo/bin\0", "/opt/homebrew", "/opt/hb");
        assert!(changed);
        assert_eq!(out, b"\0x/opt/hbfoo/bin\0\0\0\0\0\0\0".as_slice());
    }

    #[test]
    fn skips_chunks_with_control_characters_and_text_files() {
        let input = b"\0\x01\x02/opt/homebrew/lib\0";
        assert_eq!(
            patch(input, "/opt/homebrew", "/opt/hb"),
            (false, input.to_vec())
        );
        let text = b"#!/bin/sh\n/opt/homebrew/bin\n";
        assert_eq!(
            patch(text, "/opt/homebrew", "/opt/hb"),
            (false, text.to_vec())
        );
    }

    #[test]
    fn rejects_longer_prefix_naming_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        fs::write(&path, b"\0").unwrap();
        let err = patch_build_prefix(&path, "/opt/homebrew", "/opt/much-longer").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("/opt/homebrew") && msg.contains("/opt/much-longer"),
            "{msg}"
        );
    }
}
