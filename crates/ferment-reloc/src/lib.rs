//! Relocation of poured Homebrew bottles.
//!
//! A bottle stores absolute paths as placeholders such as `@@HOMEBREW_PREFIX@@` and
//! `@@HOMEBREW_CELLAR@@`: in text files, in the load commands of Mach-O binaries, and in the
//! RPATH and interpreter of ELF binaries. After a bottle is unpacked into
//! `Cellar/<name>/<version>`, [`relocate_keg`] replaces every placeholder with the real path,
//! touching only the bytes that change, and ad-hoc signs the Mach-O files it modified.
//!
//! The file-level functions ([`relocate_text_file`], [`relocate_macho_file`],
//! [`relocate_elf_file`], [`patch_build_prefix`], [`codesign_adhoc`]) can also be used alone.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use memchr::memmem;
use rayon::prelude::*;

mod adhoc;
mod elf;
mod macho;
mod prefix;
mod sign;
mod text;

pub use adhoc::rehash_in_place;
pub use elf::relocate_elf_file;
pub use macho::{
    MH_BUNDLE, MH_DYLIB, MH_EXECUTE, MachOOutcome, PathCmd, PathEdit, edit_macho_file,
    relocate_macho_file,
};
pub use prefix::patch_build_prefix;
pub use sign::codesign_adhoc;
pub use text::relocate_text_file;

/// Number of leading bytes [`classify`] looks at (Homebrew's binary-detection window).
pub const HEAD_LEN: usize = 8192;

/// What a file is, as far as relocation is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// Thin or fat Mach-O image (macOS executable, dylib or bundle).
    MachO,
    /// ELF image (Linux executable or shared object).
    Elf,
    /// No NUL byte in the head, or a script that starts with `#!`.
    Text,
    /// Any other file with a NUL byte in the head (archives, data, foreign binaries).
    Binary,
    /// Empty file: nothing to relocate.
    Other,
}

/// Classifies a file from its first bytes (up to [`HEAD_LEN`]).
///
/// `0xcafebabe` is both the fat Mach-O magic and the Java class-file magic; it is a Mach-O
/// only when the next word (the slice count) is below 45, the smallest Java major version.
pub fn classify(head: &[u8]) -> FileKind {
    match head {
        [] => FileKind::Other,
        [0xcf | 0xce, 0xfa, 0xed, 0xfe, ..] => FileKind::MachO,
        [0xca, 0xfe, 0xba, 0xbe | 0xbf, a, b, c, d, ..]
            if (1..45).contains(&u32::from_be_bytes([*a, *b, *c, *d])) =>
        {
            FileKind::MachO
        }
        [0x7f, b'E', b'L', b'F', ..] => FileKind::Elf,
        [b'#', b'!', ..] => FileKind::Text,
        _ if memchr::memchr(0, head).is_some() => FileKind::Binary,
        _ => FileKind::Text,
    }
}

/// Ordered `(from, to)` byte-string replacements, longest `from` first.
#[derive(Debug, Clone, Default)]
pub struct Replacements {
    pairs: Vec<(String, String)>,
    finders: Vec<memmem::Finder<'static>>,
}

impl Replacements {
    /// Builds the replacement list. Pairs are sorted by descending `from` length (stable, so
    /// equal-length pairs keep the caller's order); pairs with an empty `from` are dropped.
    pub fn new(mut pairs: Vec<(String, String)>) -> Replacements {
        pairs.retain(|(from, _)| !from.is_empty());
        pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        let finders = pairs
            .iter()
            .map(|(from, _)| memmem::Finder::new(from.as_bytes()).into_owned())
            .collect();
        Replacements { pairs, finders }
    }

    /// True when there is nothing to replace.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Replaces every occurrence of every pair, one pair after the other (Homebrew's
    /// `gsub` order). Returns `None` when nothing matched.
    pub(crate) fn apply(&self, input: &[u8]) -> Option<Vec<u8>> {
        let mut current: Option<Vec<u8>> = None;
        for ((from, to), finder) in self.pairs.iter().zip(&self.finders) {
            let haystack = current.as_deref().unwrap_or(input);
            let mut matches = finder.find_iter(haystack).peekable();
            if matches.peek().is_none() {
                continue;
            }
            let mut out =
                Vec::with_capacity(haystack.len() + to.len().saturating_sub(from.len()) * 4);
            let mut last = 0;
            for at in matches {
                out.extend_from_slice(&haystack[last..at]);
                out.extend_from_slice(to.as_bytes());
                last = at + from.len();
            }
            out.extend_from_slice(&haystack[last..]);
            current = Some(out);
        }
        current
    }

    /// Homebrew's `relocated_name_for`: replaces the first `from` that is a prefix of `path`.
    pub(crate) fn relocate_prefix(&self, path: &[u8]) -> Option<Vec<u8>> {
        self.pairs.iter().find_map(|(from, to)| {
            let rest = path.strip_prefix(from.as_bytes())?;
            Some([to.as_bytes(), rest].concat())
        })
    }
}

/// Options for [`relocate_keg`].
#[derive(Debug, Clone, Default)]
pub struct KegOptions {
    /// The Homebrew prefix the keg is installed under (for example `/opt/homebrew`).
    pub prefix: PathBuf,
    /// Bottle cellar `:any_skip_relocation`: leave Mach-O and ELF linkage alone.
    pub skip_linkage: bool,
    /// `(old, new)` build prefix for path-cellar bottles poured into another prefix.
    pub build_prefix: Option<(String, String)>,
    /// Ad-hoc sign modified Mach-O files (macOS only; ignored elsewhere).
    pub sign: bool,
    /// The keg is `gcc` or `gcc@N` (keeps versioned `lib/gcc/N` RPATH entries).
    pub keg_is_gcc: bool,
    /// The keg is `glibc` or `glibc@N`: its ELF files are never patched.
    pub keg_is_glibc: bool,
}

/// What [`relocate_keg`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KegReport {
    /// Changed files relative to the keg, sorted (for `INSTALL_RECEIPT.json` `changed_files`).
    pub changed_files: Vec<PathBuf>,
    /// Number of files ad-hoc signed.
    pub signed: usize,
    /// Binaries left unchanged because their headers could not be parsed, with the reason
    /// (Homebrew also skips unreadable Mach-O files instead of failing the install).
    pub skipped: Vec<(PathBuf, String)>,
}

/// Relocates the candidate `files` of one keg in parallel and signs what needs it.
///
/// `files` are keg-relative or absolute paths found while unpacking (files that contain
/// `@@HOMEBREW_` or have Mach-O/ELF magic). Paths that leave the keg, symlinks, non-regular
/// files and `.brew/*.rb` are ignored. Hard links are processed once and keep sharing one inode.
pub fn relocate_keg(
    keg: &Path,
    files: &[PathBuf],
    repl: &Replacements,
    opts: &KegOptions,
) -> io::Result<KegReport> {
    if let Some((old, new)) = &opts.build_prefix {
        prefix::check_lengths(old, new)?;
    }
    let keg_real = keg.canonicalize().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "cannot relocate keg {}: {e}. Pass the directory the bottle was unpacked into",
                keg.display()
            ),
        )
    })?;

    let mut by_inode: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
    for file in files {
        let path = if file.is_absolute() {
            file.clone()
        } else {
            keg.join(file)
        };
        let Ok(rel) = path.strip_prefix(keg) else {
            continue;
        };
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            continue;
        }
        if rel.starts_with(".brew") && rel.extension().is_some_and(|ext| ext == "rb") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        // A symlinked parent directory could point outside the keg.
        let inside = path
            .parent()
            .and_then(|dir| dir.canonicalize().ok())
            .is_some_and(|dir| dir.starts_with(&keg_real));
        if inside {
            by_inode
                .entry((meta.dev(), meta.ino()))
                .or_default()
                .push(path);
        }
    }
    let mut groups: Vec<Vec<PathBuf>> = by_inode.into_values().collect();
    for group in &mut groups {
        group.sort();
        group.dedup();
    }

    struct Done {
        changed: bool,
        sign: bool,
        new_inode: bool,
        skipped: Option<String>,
    }
    let done: Vec<Done> = groups
        .par_iter()
        .map(|group| {
            let path = &group[0];
            let run = || -> io::Result<Done> {
                let mut head = Vec::with_capacity(HEAD_LEN);
                File::open(path)?
                    .take(HEAD_LEN as u64)
                    .read_to_end(&mut head)?;
                let kind = classify(&head);
                let mut done = Done {
                    changed: false,
                    sign: false,
                    new_inode: false,
                    skipped: None,
                };
                let linkage =
                    match kind {
                        FileKind::MachO if !opts.skip_linkage => relocate_macho_file(path, repl)
                            .map(|o| {
                                done.new_inode = o.used_install_name_tool;
                                done.sign = o.needs_signing;
                                o.changed
                            }),
                        FileKind::Elf if !opts.skip_linkage && !opts.keg_is_glibc => {
                            relocate_elf_file(path, &opts.prefix, repl, opts.keg_is_gcc)
                        }
                        FileKind::Text => relocate_text_file(path, repl)
                            .inspect(|&changed| done.new_inode = changed),
                        _ => Ok(false),
                    };
                match linkage {
                    Ok(changed) => done.changed = changed,
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        done.skipped = Some(e.to_string());
                        return Ok(done);
                    }
                    Err(e) => return Err(e),
                }
                if let Some((old, new)) = &opts.build_prefix
                    && matches!(kind, FileKind::MachO | FileKind::Elf | FileKind::Binary)
                    && patch_build_prefix(path, old, new)?
                {
                    done.changed = true;
                    done.sign |= kind == FileKind::MachO;
                }
                Ok(done)
            };
            run().map_err(|e| {
                io::Error::new(e.kind(), format!("relocating {}: {e}", path.display()))
            })
        })
        .collect::<io::Result<_>>()?;

    let mut report = KegReport::default();
    if opts.sign && cfg!(target_os = "macos") {
        // Re-hash existing ad-hoc signatures in place; only files that have
        // no usable ad-hoc signature go to the `codesign` subprocess.
        let needs_sign: Vec<&PathBuf> = groups
            .iter()
            .zip(&done)
            .filter(|(_, d)| d.sign)
            .map(|(group, _)| &group[0])
            .collect();
        let to_sign: Vec<PathBuf> = needs_sign
            .par_iter()
            .map(|path| rehash_in_place(path).map(|ok| (!ok).then(|| (*path).clone())))
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            // Intel Macs run unsigned code: only repair signatures the edit broke.
            .filter(|path| cfg!(target_arch = "aarch64") || sign::signature_invalid(path))
            .collect();
        codesign_adhoc(&to_sign)?;
        report.signed = needs_sign.len();
    }
    for (group, d) in groups.iter().zip(done) {
        if let Some(reason) = d.skipped {
            report.skipped.push((
                group[0]
                    .strip_prefix(keg)
                    .unwrap_or(&group[0])
                    .to_path_buf(),
                reason,
            ));
        }
        if !d.changed {
            continue;
        }
        let first = &group[0];
        if d.new_inode || group.len() > 1 {
            let ino = fs::symlink_metadata(first)?.ino();
            for other in &group[1..] {
                if fs::symlink_metadata(other)?.ino() != ino {
                    let tmp = temp_path(other);
                    fs::hard_link(first, &tmp)?;
                    fs::rename(&tmp, other)?;
                }
            }
        }
        report.changed_files.extend(
            group
                .iter()
                .map(|path| path.strip_prefix(keg).unwrap_or(path).to_path_buf()),
        );
    }
    report.changed_files.sort();
    report.skipped.sort();
    Ok(report)
}

/// Error for a binary whose headers do not parse; [`relocate_keg`] skips such files.
pub(crate) fn malformed(path: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{} has malformed headers ({what}); it was left unchanged. Re-download the bottle if it \
             is corrupt, or pass only files that classify() reports as Mach-O or ELF",
            path.display()
        ),
    )
}

/// Reads an unsigned integer of `size` bytes (1 to 8) at `at`, `None` when out of bounds.
pub(crate) fn get_uint(buf: &[u8], at: usize, size: usize, le: bool) -> Option<u64> {
    let bytes = buf.get(at..at.checked_add(size)?)?;
    let fold = |acc: u64, &b: &u8| acc << 8 | u64::from(b);
    Some(if le {
        bytes.iter().rev().fold(0, fold)
    } else {
        bytes.iter().fold(0, fold)
    })
}

/// Writes the low `size` bytes of `value` at `at`, `None` when out of bounds.
pub(crate) fn put_uint(buf: &mut [u8], at: usize, size: usize, le: bool, value: u64) -> Option<()> {
    let bytes = buf.get_mut(at..at.checked_add(size)?)?;
    for (i, slot) in bytes.iter_mut().enumerate() {
        let shift = if le { i } else { size - 1 - i } * 8;
        *slot = (value >> shift) as u8;
    }
    Some(())
}

/// Runs `edit` with owner write permission on `path`, restoring the original mode after
/// (bottle files are often `-r-xr-xr-x`).
pub(crate) fn with_writable<T>(path: &Path, edit: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let perms = fs::metadata(path)?.permissions();
    if perms.mode() & 0o200 != 0 {
        return edit();
    }
    fs::set_permissions(path, Permissions::from_mode(perms.mode() | 0o200))?;
    let result = edit();
    let restored = fs::set_permissions(path, perms);
    let value = result?;
    restored?;
    Ok(value)
}

/// Writes only the byte runs where `new` differs from `old` (runs closer than 16 bytes are
/// merged), plus any bytes of `new` past the end of `old`, at file offset `base`.
pub(crate) fn write_changed(file: &File, base: u64, old: &[u8], new: &[u8]) -> io::Result<()> {
    let common = old.len().min(new.len());
    let mut i = 0;
    while i < common {
        if old[i] == new[i] {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        let mut j = end;
        while j < common && j - end < 16 {
            if old[j] != new[j] {
                end = j + 1;
            }
            j += 1;
        }
        file.write_all_at(&new[start..end], base + start as u64)?;
        i = j;
    }
    if new.len() > common {
        file.write_all_at(&new[common..], base + common as u64)?;
    }
    Ok(())
}

/// A unique, hidden sibling path of `path` for atomic replacement.
pub(crate) fn temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    path.with_file_name(format!(
        ".{name}.fm-reloc-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Replaces `path` with what `write` puts into a temporary file in the same directory, then
/// renames it over `path`, keeping the permissions. When `write` returns `false` the
/// temporary file is removed and `path` is left alone. A replaced file gets a new inode
/// (hard links must be re-linked). Returns whether `path` was replaced.
pub(crate) fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<bool>,
) -> io::Result<bool> {
    let perms = fs::metadata(path)?.permissions();
    let tmp = temp_path(path);
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| write(&mut file))
        .and_then(|keep| {
            if keep {
                fs::set_permissions(&tmp, perms)?;
                fs::rename(&tmp, path)?;
            }
            Ok(keep)
        });
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repl(pairs: &[(&str, &str)]) -> Replacements {
        Replacements::new(
            pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        )
    }

    #[test]
    fn classify_recognises_kinds() {
        assert_eq!(classify(b""), FileKind::Other);
        assert_eq!(classify(&[0xcf, 0xfa, 0xed, 0xfe, 0, 0]), FileKind::MachO);
        assert_eq!(classify(&[0xce, 0xfa, 0xed, 0xfe]), FileKind::MachO);
        assert_eq!(
            classify(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]),
            FileKind::MachO
        );
        // Java class file: minor 0, major 65.
        assert_eq!(
            classify(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65]),
            FileKind::Binary
        );
        assert_eq!(classify(b"\x7fELF\x02\x01\x01\0"), FileKind::Elf);
        assert_eq!(classify(b"#!/bin/sh\n\0"), FileKind::Text);
        assert_eq!(classify(b"plain text\n"), FileKind::Text);
        assert_eq!(classify(b"!<arch>\n\0\0"), FileKind::Binary);
    }

    #[test]
    fn replacements_apply_longest_first_and_report_no_change() {
        let r = repl(&[("@@P@@", "/p"), ("@@P@@/Cellar", "/c")]);
        assert_eq!(
            r.apply(b"a @@P@@/Cellar/x @@P@@/bin").unwrap(),
            b"a /c/x /p/bin"
        );
        assert_eq!(r.apply(b"nothing here"), None);
        assert!(repl(&[("", "x")]).is_empty());
        assert_eq!(r.relocate_prefix(b"@@P@@/Cellar/x").unwrap(), b"/c/x");
        assert_eq!(r.relocate_prefix(b"/usr/lib/@@P@@"), None);
    }

    #[test]
    fn uint_helpers_round_trip_and_bound_check() {
        let mut buf = [0u8; 8];
        put_uint(&mut buf, 0, 4, true, 0x1234_5678).unwrap();
        assert_eq!(buf[..4], [0x78, 0x56, 0x34, 0x12]);
        assert_eq!(get_uint(&buf, 0, 4, true), Some(0x1234_5678));
        put_uint(&mut buf, 4, 4, false, 0x0102_0304).unwrap();
        assert_eq!(get_uint(&buf, 4, 4, false), Some(0x0102_0304));
        assert_eq!(get_uint(&buf, 6, 4, true), None);
        assert_eq!(get_uint(&buf, usize::MAX, 4, true), None);
        assert!(put_uint(&mut buf, 7, 2, true, 1).is_none());
    }

    #[test]
    fn write_changed_writes_only_differences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let old = vec![b'a'; 100];
        fs::write(&path, &old).unwrap();
        let mut new = old.clone();
        new[10] = b'b';
        new[50] = b'c';
        new.extend_from_slice(b"tail");
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        write_changed(&file, 0, &old, &new).unwrap();
        assert_eq!(fs::read(&path).unwrap(), new);
    }

    #[test]
    fn with_writable_restores_read_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro");
        fs::write(&path, b"x").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o555)).unwrap();
        with_writable(&path, || fs::write(&path, b"y")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"y");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }

    #[test]
    fn keg_relocates_text_keeps_hard_links_and_ignores_escapes() {
        let root = tempfile::tempdir().unwrap();
        let keg = root.path().join("Cellar/foo/1.0");
        fs::create_dir_all(keg.join("bin")).unwrap();
        fs::create_dir_all(keg.join(".brew")).unwrap();
        fs::write(
            keg.join("bin/a"),
            "#!/bin/sh\nexec @@HOMEBREW_PREFIX@@/bin/x\n",
        )
        .unwrap();
        fs::hard_link(keg.join("bin/a"), keg.join("bin/b")).unwrap();
        fs::write(keg.join(".brew/foo.rb"), "@@HOMEBREW_PREFIX@@").unwrap();
        fs::write(root.path().join("outside"), "@@HOMEBREW_PREFIX@@").unwrap();
        fs::write(keg.join("plain"), "nothing").unwrap();
        let r = repl(&[("@@HOMEBREW_PREFIX@@", "/pfx")]);
        let files: Vec<PathBuf> = [
            "bin/a",
            "bin/b",
            ".brew/foo.rb",
            "../../../outside",
            "plain",
            "missing",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let opts = KegOptions {
            prefix: "/pfx".into(),
            ..KegOptions::default()
        };
        let report = relocate_keg(&keg, &files, &r, &opts).unwrap();
        assert_eq!(
            report.changed_files,
            [PathBuf::from("bin/a"), PathBuf::from("bin/b")]
        );
        assert_eq!(
            fs::read_to_string(keg.join("bin/b")).unwrap(),
            "#!/bin/sh\nexec /pfx/bin/x\n"
        );
        let (a, b) = (
            fs::metadata(keg.join("bin/a")).unwrap(),
            fs::metadata(keg.join("bin/b")).unwrap(),
        );
        assert_eq!(a.ino(), b.ino());
        assert_eq!(
            fs::read_to_string(keg.join(".brew/foo.rb")).unwrap(),
            "@@HOMEBREW_PREFIX@@"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("outside")).unwrap(),
            "@@HOMEBREW_PREFIX@@"
        );
        // Idempotent: a second run changes nothing.
        let again = relocate_keg(&keg, &files, &r, &opts).unwrap();
        assert!(again.changed_files.is_empty());
    }

    #[test]
    fn keg_skips_malformed_binaries() {
        let root = tempfile::tempdir().unwrap();
        let keg = root.path().join("k");
        fs::create_dir_all(&keg).unwrap();
        fs::write(keg.join("bad"), [0xcf, 0xfa, 0xed, 0xfe, 1, 2, 3]).unwrap();
        let report = relocate_keg(
            &keg,
            &[PathBuf::from("bad")],
            &repl(&[("@@HOMEBREW_PREFIX@@", "/p")]),
            &KegOptions::default(),
        )
        .unwrap();
        assert!(report.changed_files.is_empty());
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, PathBuf::from("bad"));
    }

    #[test]
    fn keg_rejects_longer_build_prefix_before_touching_files() {
        let root = tempfile::tempdir().unwrap();
        let opts = KegOptions {
            build_prefix: Some(("/opt/homebrew".into(), "/a/much/longer/prefix".into())),
            ..KegOptions::default()
        };
        let err = relocate_keg(root.path(), &[], &Replacements::default(), &opts).unwrap_err();
        assert!(err.to_string().contains("/a/much/longer/prefix"), "{err}");
    }
}
