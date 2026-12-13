//! Placeholder replacement in text files.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use memchr::memmem;

use crate::Replacements;

/// Text files up to this size are replaced in memory; larger ones are streamed.
const IN_MEMORY: u64 = 1 << 20;

/// Bytes read per step when streaming.
const STREAM_CHUNK: usize = 1 << 16;

/// Replaces every placeholder pair in the text file at `path`.
///
/// The file is rewritten atomically (temporary file in the same directory, same permissions,
/// rename) and only when something changed; the return value says whether it did. The rename
/// gives the file a new inode, so other hard links to it keep the old content
/// ([`crate::relocate_keg`] re-links them). Files larger than 1 MiB are streamed, so memory
/// does not grow with the file.
pub fn relocate_text_file(path: &Path, repl: &Replacements) -> io::Result<bool> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() > IN_MEMORY {
        return relocate_streaming(path, file, repl, STREAM_CHUNK);
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let Some(new) = repl.apply(&data) else {
        return Ok(false);
    };
    crate::atomic_write(path, |out| out.write_all(&new).map(|()| true))
}

/// [`relocate_text_file`] without holding the file in memory: one [`Gsub`] stage per pair,
/// in order, so the result is the same as [`Replacements::apply`]. Nothing changed exactly
/// when no stage found its placeholder; the temporary copy is then dropped.
fn relocate_streaming(
    path: &Path,
    file: File,
    repl: &Replacements,
    chunk: usize,
) -> io::Result<bool> {
    let hits = Cell::new(0usize);
    let mut reader: Box<dyn Read + '_> = Box::new(file);
    for ((_, to), finder) in repl.pairs.iter().zip(&repl.finders) {
        reader = Box::new(Gsub {
            inner: reader,
            finder,
            to: to.as_bytes(),
            chunk,
            pending: Vec::new(),
            ready: Vec::new(),
            ready_at: 0,
            eof: false,
            hits: &hits,
        });
    }
    crate::atomic_write(path, |out| {
        io::copy(&mut reader, out)?;
        Ok(hits.get() > 0)
    })
}

/// One `gsub` pass as a reader: the bytes of `inner` with every match of `finder` replaced
/// by `to`, leftmost first and without overlaps, like [`Replacements::apply`].
struct Gsub<'a> {
    inner: Box<dyn Read + 'a>,
    finder: &'a memmem::Finder<'static>,
    to: &'a [u8],
    /// Bytes read from `inner` per step.
    chunk: usize,
    /// Input not yet decided: its tail may be the start of a match.
    pending: Vec<u8>,
    /// Output not yet returned, from `ready_at` on.
    ready: Vec<u8>,
    ready_at: usize,
    eof: bool,
    hits: &'a Cell<usize>,
}

impl Read for Gsub<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.ready_at == self.ready.len() {
            if self.eof && self.pending.is_empty() {
                return Ok(0);
            }
            self.ready.clear();
            self.ready_at = 0;
            if !self.eof {
                let got = self
                    .inner
                    .by_ref()
                    .take(self.chunk as u64)
                    .read_to_end(&mut self.pending)?;
                self.eof = got < self.chunk;
            }
            let from_len = self.finder.needle().len();
            let mut last = 0;
            for at in self.finder.find_iter(&self.pending) {
                self.ready.extend_from_slice(&self.pending[last..at]);
                self.ready.extend_from_slice(self.to);
                last = at + from_len;
                self.hits.set(self.hits.get() + 1);
            }
            // Keep the last `from_len - 1` bytes unless at the end: a match may start there.
            let cut = if self.eof {
                self.pending.len()
            } else {
                last.max(self.pending.len().saturating_sub(from_len - 1))
            };
            self.ready.extend_from_slice(&self.pending[last..cut]);
            self.pending.drain(..cut);
        }
        let n = out.len().min(self.ready.len() - self.ready_at);
        out[..n].copy_from_slice(&self.ready[self.ready_at..self.ready_at + n]);
        self.ready_at += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn repl() -> Replacements {
        Replacements::new(vec![
            ("@@HOMEBREW_PREFIX@@".into(), "/opt/fm".into()),
            ("@@HOMEBREW_CELLAR@@".into(), "/opt/fm/Cellar".into()),
            ("@@HOMEBREW_LIBRARY@@".into(), "/opt/fm/Library".into()),
        ])
    }

    #[test]
    fn replaces_all_placeholders_and_keeps_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.pc");
        fs::write(
            &path,
            "prefix=@@HOMEBREW_PREFIX@@\nlib=@@HOMEBREW_CELLAR@@/foo/1/lib @@HOMEBREW_LIBRARY@@\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(relocate_text_file(&path, &repl()).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "prefix=/opt/fm\nlib=/opt/fm/Cellar/foo/1/lib /opt/fm/Library\n"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o444
        );
        let leftovers = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 1, "temporary file left behind");
    }

    #[test]
    fn unchanged_file_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("README");
        fs::write(&path, "no placeholders").unwrap();
        let ino = fs::metadata(&path).unwrap().ino();
        assert!(!relocate_text_file(&path, &repl()).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
    }

    /// Streaming gives the same bytes as the in-memory `apply`, for placeholders that
    /// straddle a read boundary, sit at the very start or end, and for a replacement that
    /// creates a match for a later pair (pairs are applied one after the other).
    #[test]
    fn streaming_matches_in_memory_replacement() {
        let pairs = Replacements::new(vec![
            ("@@HOMEBREW_PREFIX@@".into(), "/opt/fm".into()),
            ("@@HOMEBREW_CELLAR@@".into(), "/opt/fm/Cellar".into()),
            ("@@A@@".into(), "@@B".into()),
            ("@@B@@".into(), "<b>".into()),
        ]);
        let pieces: [&[u8]; 7] = [
            b"@@HOMEBREW_PREFIX@@",
            b"@@HOMEBREW_CELLAR@@/x",
            b"@@A@@@@",
            b"@@HOMEBREW_",
            b"text ",
            b"@",
            b"\n",
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        let mut state = 0x9e37_79b9_u32;
        for case in 0..6 {
            let mut input = Vec::new();
            if case % 2 == 0 {
                input.extend_from_slice(pieces[0]);
            }
            while input.len() < 3000 + case * 517 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                input.extend_from_slice(pieces[state as usize % pieces.len()]);
            }
            if case % 3 == 0 {
                input.extend_from_slice(pieces[1]);
            }
            let expected = pairs.apply(&input);
            for chunk in [1, 2, 5, 19, 64, 4096] {
                let _ = fs::remove_file(&path);
                fs::write(&path, &input).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
                let file = File::open(&path).unwrap();
                let changed = relocate_streaming(&path, file, &pairs, chunk).unwrap();
                assert_eq!(changed, expected.is_some(), "case {case}, chunk {chunk}");
                let out = fs::read(&path).unwrap();
                assert!(
                    out == expected.clone().unwrap_or_else(|| input.clone()),
                    "case {case}, chunk {chunk}: bytes differ"
                );
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o555
                );
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            }
        }
        // Nothing to replace: the file keeps its inode and no temporary file is left.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"plain text without placeholders\n".repeat(100)).unwrap();
        let ino = fs::metadata(&path).unwrap().ino();
        let file = File::open(&path).unwrap();
        assert!(!relocate_streaming(&path, file, &pairs, 7).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn large_text_file_is_streamed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.pc");
        let line = b"prefix=@@HOMEBREW_PREFIX@@ cellar=@@HOMEBREW_CELLAR@@/x\n";
        let input = line.repeat(IN_MEMORY as usize / line.len() + 10);
        fs::write(&path, &input).unwrap();
        assert!(relocate_text_file(&path, &repl()).unwrap());
        assert!(fs::read(&path).unwrap() == repl().apply(&input).unwrap());
    }
}
