//! Same-length build-prefix patching in binaries (Homebrew `relocate_build_prefix`).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use memchr::memmem;

use crate::FileKind;

/// Longest NUL-delimited chunk that is treated as a C string (Homebrew's
/// `MAX_C_STRING_BYTESIZE`): longer runs are length-prefixed data such as V8 snapshots.
const MAX_C_STRING: usize = 16_384;

/// New bytes scanned per read. Each read also keeps `MAX_C_STRING + 1` bytes before and
/// after the scanned range, so the C string around every match is in the buffer.
const WINDOW: usize = 1 << 16;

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
/// `false`. The file is read in 64 KiB windows and only the changed byte ranges are written.
pub fn patch_build_prefix(path: &Path, old: &str, new: &str) -> io::Result<bool> {
    check_lengths(old, new)?;
    if old.is_empty() || old == new {
        return Ok(false);
    }
    patch_windowed(path, old.as_bytes(), new.as_bytes(), WINDOW)
}

/// [`patch_build_prefix`] scanning `window` new bytes per read.
fn patch_windowed(path: &Path, old: &[u8], new: &[u8], window: usize) -> io::Result<bool> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut head = vec![0; file_len.min(crate::HEAD_LEN as u64) as usize];
    file.read_exact_at(&mut head, 0)?;
    // A match never spans a NUL, so a chunk always holds the whole of `old`: a NUL in `old`
    // or an `old` longer than a C string can never be replaced.
    if matches!(crate::classify(&head), FileKind::Text | FileKind::Other)
        || old.len() > MAX_C_STRING
        || memchr::memchr(0, old).is_some()
    {
        return Ok(false);
    }
    drop(head);

    // A chunk is a C string only when its NULs lie at most `margin` bytes before and after
    // a match, so `margin` bytes on each side of the scanned range are enough to decide.
    let margin = MAX_C_STRING + 1;
    let finder = memmem::Finder::new(old);
    let mut buf: Vec<u8> = Vec::with_capacity(window + 2 * margin);
    // File offset of `buf[0]`, start of the range not scanned yet, end of the last chunk
    // replaced (later matches inside it were handled with it).
    let (mut buf_at, mut scanned, mut done_to) = (0u64, 0u64, 0u64);
    // (file offset, old bytes, new bytes) of every replaced chunk.
    let mut patches: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::new();
    loop {
        let filled = buf.len();
        let buf_end = buf_at + filled as u64;
        let more = ((window + 2 * margin - filled) as u64).min(file_len - buf_end) as usize;
        buf.resize(filled + more, 0);
        file.read_exact_at(&mut buf[filled..], buf_end)?;
        let buf_end = buf_end + more as u64;
        let eof = buf_end == file_len;
        let scan_end = if eof {
            buf_end
        } else {
            buf_end - margin as u64
        };
        let from = (scanned - buf_at) as usize;
        for hit in finder.find_iter(&buf[from..]) {
            let at = from + hit;
            let file_at = buf_at + at as u64;
            if file_at >= scan_end {
                break;
            }
            if file_at < done_to {
                continue;
            }
            let lo = at.saturating_sub(margin);
            let start = match memchr::memrchr(0, &buf[lo..at]) {
                Some(nul) => lo + nul + 1,
                None if buf_at + lo as u64 == 0 => 0,
                None => continue, // longer than a C string
            };
            let hi = (at + margin).min(buf.len());
            let end = match memchr::memchr(0, &buf[at..hi]) {
                Some(nul) => at + nul,
                None if eof && hi == buf.len() => hi,
                None => continue, // longer than a C string
            };
            let chunk = &buf[start..end];
            if let Some(replacement) = replace_c_string(chunk, &finder, old, new) {
                done_to = buf_at + end as u64;
                if replacement != chunk {
                    patches.push((buf_at + start as u64, chunk.to_vec(), replacement));
                }
            }
        }
        if eof {
            break;
        }
        scanned = scan_end;
        let keep_from = scanned.saturating_sub(margin as u64).max(buf_at);
        buf.drain(..(keep_from - buf_at) as usize);
        buf_at = keep_from;
    }
    drop(file);
    if patches.is_empty() {
        return Ok(false);
    }
    crate::with_writable(path, || {
        let file = OpenOptions::new().write(true).open(path)?;
        for (at, before, after) in &patches {
            crate::write_changed(&file, *at, before, after)?;
        }
        Ok(())
    })?;
    Ok(true)
}

/// The new bytes of one NUL-delimited `chunk` that contains `old`, or `None` when the chunk
/// is not a C string (longer than 16 KiB, not UTF-8, or with control characters).
fn replace_c_string(
    chunk: &[u8],
    finder: &memmem::Finder<'_>,
    old: &[u8],
    new: &[u8],
) -> Option<Vec<u8>> {
    let is_c_string = chunk.len() <= MAX_C_STRING
        && std::str::from_utf8(chunk).is_ok_and(|s| {
            s.chars()
                .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        });
    if !is_c_string {
        return None;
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
    if finder.find(&padded).is_none() {
        return Some(padded);
    }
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
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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

    /// The whole-file implementation this module used before it read in windows, kept as
    /// the reference the windowed version must match byte for byte.
    fn whole_file_patch(original: &[u8], old: &str, new: &str) -> Vec<u8> {
        if matches!(
            crate::classify(&original[..original.len().min(crate::HEAD_LEN)]),
            FileKind::Text | FileKind::Other
        ) {
            return original.to_vec();
        }
        let (old, new) = (old.as_bytes(), new.as_bytes());
        let finder = memmem::Finder::new(old);
        let mut data = original.to_vec();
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
        data
    }

    /// Pseudo-random binaries built from pieces that exercise every rule: the prefix with
    /// and without a path boundary, partial prefixes, NULs, control bytes, invalid UTF-8,
    /// C strings just under and over 16 KiB, a match at the very start and at the very end.
    fn generated(seed: u32, old: &str) -> Vec<u8> {
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut out = Vec::new();
        if seed.is_multiple_of(3) {
            out.extend_from_slice(old.as_bytes());
            out.extend_from_slice(b"/lib\0");
        } else {
            out.extend_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 0, 0]);
        }
        while out.len() < 60_000 + (seed as usize % 7) * 9_000 {
            match next() % 14 {
                0 | 1 => out.extend_from_slice(old.as_bytes()),
                2 => out.push(b'/'),
                3 => out.push(b':'),
                4 | 5 => out.push(0),
                6 => out.extend_from_slice(&old.as_bytes()[..old.len() / 2]),
                7 => out.push(0x01),
                8 => out.push(0xff),
                9 => {
                    let run = MAX_C_STRING - 40 + (next() % 80) as usize;
                    out.push(0);
                    out.extend(std::iter::repeat_n(b'a', run / 2));
                    out.extend_from_slice(old.as_bytes());
                    out.extend(std::iter::repeat_n(b'b', run / 2));
                    out.push(0);
                }
                _ => out.extend_from_slice(b"lib/x"),
            }
        }
        match seed % 4 {
            0 => out.extend_from_slice(old.as_bytes()),
            1 => {
                out.extend_from_slice(old.as_bytes());
                out.extend_from_slice(b"/share");
            }
            2 => out.push(0),
            _ => {}
        }
        out
    }

    #[test]
    fn windowed_patch_matches_whole_file_patch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        let pairs = [
            ("/opt/homebrew", "/opt/hb"),
            ("/opt/homebrew", "/usr/local"),
            ("/home/linuxbrew/.linuxbrew", "/home/linuxbrew/.linuxbrew"),
            ("/home/linuxbrew/.linuxbrew", "/x"),
        ];
        let mut changed_any = 0;
        for seed in 0..12u32 {
            for (old, new) in pairs {
                let input = generated(seed, old);
                let expected = whole_file_patch(&input, old, new);
                for window in [old.len(), 100, 1000, WINDOW] {
                    fs::write(&path, &input).unwrap();
                    let changed = if old == new {
                        patch_build_prefix(&path, old, new).unwrap()
                    } else {
                        patch_windowed(&path, old.as_bytes(), new.as_bytes(), window).unwrap()
                    };
                    let out = fs::read(&path).unwrap();
                    assert!(
                        out == expected,
                        "seed {seed}, {old} -> {new}, window {window}: bytes differ"
                    );
                    assert_eq!(changed, expected != input, "seed {seed}, window {window}");
                    changed_any += usize::from(changed);
                }
            }
        }
        assert!(
            changed_any > 50,
            "the generated inputs must contain patchable strings"
        );
    }

    #[test]
    fn patches_a_match_that_straddles_a_window_boundary() {
        let old = "/opt/homebrew";
        let window = 64;
        // The first read ends `MAX_C_STRING + 1` bytes after the first scanned range.
        let boundary = window + MAX_C_STRING + 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        for at in boundary - old.len() - 2..boundary + 2 {
            let mut input = vec![0u8; 3 * boundary];
            input[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
            input[at..at + old.len()].copy_from_slice(old.as_bytes());
            input[at + old.len()..at + old.len() + 4].copy_from_slice(b"/lib");
            fs::write(&path, &input).unwrap();
            assert!(patch_windowed(&path, old.as_bytes(), b"/opt/hb", window).unwrap());
            let out = fs::read(&path).unwrap();
            assert!(
                out == whole_file_patch(&input, old, "/opt/hb"),
                "match at {at}"
            );
            assert_eq!(&out[at..at + 17], b"/opt/hb///////lib", "match at {at}");
        }
    }
}
