//! Mach-O load-command relocation (install names and rpaths), thin and fat.
//!
//! Only the header and load commands of each architecture slice are read. A path is
//! rewritten in place when it fits in its command; otherwise the command grows (size rounded
//! to 8, or 4 for 32-bit images) and the following commands move down, which is allowed while
//! the load commands end at or before the first section data in the file (the "header
//! padding" that `-headerpad_max_install_names` reserves). When that room is exhausted,
//! `install_name_tool` rewrites the file instead.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use crate::{Replacements, get_uint, malformed, put_uint};

const LC_SEGMENT: u32 = 0x1;
const LC_LOAD_DYLIB: u32 = 0xc;
const LC_ID_DYLIB: u32 = 0xd;
const LC_SEGMENT_64: u32 = 0x19;
const LC_LAZY_LOAD_DYLIB: u32 = 0x20;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_RPATH: u32 = 0x8000_001c;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001f;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x8000_0023;

/// What [`relocate_macho_file`] did to a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MachOOutcome {
    /// At least one install name or rpath was rewritten.
    pub changed: bool,
    /// The code signature is now invalid; sign with [`crate::codesign_adhoc`].
    pub needs_signing: bool,
    /// The header padding was too small, so `install_name_tool` rewrote the file.
    pub used_install_name_tool: bool,
}

/// Which load command holds a path that [`edit_macho_file`] shows its callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCmd {
    /// `LC_ID_DYLIB`: the install name of a dylib.
    Id,
    /// `LC_LOAD_DYLIB` and its weak, re-export, lazy and upward variants.
    Load,
    /// `LC_RPATH`.
    Rpath,
}

/// What [`edit_macho_file`]'s callback does with one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathEdit {
    Keep,
    Replace(Vec<u8>),
    /// Remove the load command (only `LC_RPATH` commands can be removed).
    Delete,
}

/// Mach-O `filetype` values (`MH_EXECUTE`, `MH_DYLIB`, `MH_BUNDLE`).
pub const MH_EXECUTE: u32 = 0x2;
pub const MH_DYLIB: u32 = 0x6;
pub const MH_BUNDLE: u32 = 0x8;

/// One rewritten path, kept for the `install_name_tool` fallback.
#[derive(Debug, PartialEq, Eq)]
struct PathChange {
    cmd: u32,
    old: Vec<u8>,
    new: Vec<u8>,
}

/// Result of rewriting the header and load commands of one thin image.
#[derive(Debug, PartialEq, Eq)]
enum Rewrite {
    Unchanged,
    /// New header plus load commands, at least as long as the old ones.
    Done(Vec<u8>),
    /// The grown load commands would overlap section data.
    NoRoom {
        needed: u64,
        available: u64,
    },
}

/// Rewrites install names (`LC_ID_DYLIB`, `LC_LOAD_DYLIB` and its weak, re-export, lazy and
/// upward variants) and `LC_RPATH` entries of every slice in the Mach-O file at `path`.
///
/// For each path, the first replacement whose `from` is a prefix of the path is applied
/// (Homebrew's `relocated_name_for`). Only changed byte ranges are written, after all slices
/// were checked. Returns [`io::ErrorKind::InvalidData`] when the headers do not parse.
pub fn relocate_macho_file(path: &Path, repl: &Replacements) -> io::Result<MachOOutcome> {
    edit_macho_file(path, &mut |_, _, old| match repl.relocate_prefix(old) {
        Some(new) if new != old => PathEdit::Replace(new),
        _ => PathEdit::Keep,
    })
}

/// Shows `edit` every install name and rpath of every slice of the Mach-O
/// file at `path`, with the slice's `filetype` ([`MH_EXECUTE`], ...), and
/// applies the edits it returns. A callback that always returns
/// [`PathEdit::Keep`] only reads the file.
pub fn edit_macho_file(
    path: &Path,
    edit: &mut dyn FnMut(u32, PathCmd, &[u8]) -> PathEdit,
) -> io::Result<MachOOutcome> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut head = [0u8; 8];
    file.read_exact_at(&mut head, 0)
        .map_err(|_| malformed(path, "file shorter than a Mach-O header"))?;
    let magic = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let slices: Vec<(u64, u64)> = if magic == 0xcafe_babe || magic == 0xcafe_babf {
        let count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let entry = if magic == 0xcafe_babe { 20 } else { 32 };
        if count == 0 || count >= 45 {
            return Err(malformed(
                path,
                "fat header with an implausible slice count",
            ));
        }
        let mut table = vec![0u8; count * entry];
        file.read_exact_at(&mut table, 8)
            .map_err(|_| malformed(path, "truncated fat header"))?;
        (0..count)
            .map(|i| {
                let at = i * entry;
                let (offset, size) = if entry == 20 {
                    (
                        get_uint(&table, at + 8, 4, false),
                        get_uint(&table, at + 12, 4, false),
                    )
                } else {
                    (
                        get_uint(&table, at + 8, 8, false),
                        get_uint(&table, at + 16, 8, false),
                    )
                };
                offset
                    .zip(size)
                    .filter(|(o, s)| o.checked_add(*s).is_some_and(|end| end <= file_len))
            })
            .collect::<Option<_>>()
            .ok_or_else(|| malformed(path, "fat slice outside the file"))?
    } else {
        vec![(0, file_len)]
    };

    let mut changes = Vec::new();
    let mut edits = Vec::new();
    let mut no_room = None;
    for (offset, size) in slices {
        let mut header = [0u8; 32];
        file.read_exact_at(&mut header, offset)
            .map_err(|_| malformed(path, "truncated Mach-O header"))?;
        let header_len: u64 = match header[..4] {
            [0xcf, 0xfa, 0xed, 0xfe] => 32,
            [0xce, 0xfa, 0xed, 0xfe] => 28,
            // Big-endian (PowerPC) slices are not relocated, like Homebrew on current macOS.
            _ => continue,
        };
        let sizeofcmds = get_uint(&header, 20, 4, true).unwrap_or(0);
        let region_len = header_len + sizeofcmds;
        if region_len > size {
            return Err(malformed(path, "load commands larger than the image"));
        }
        let mut region = vec![0u8; region_len as usize];
        file.read_exact_at(&mut region, offset)?;
        match rewrite_image(&region, size, edit, &mut changes)
            .ok_or_else(|| malformed(path, "invalid load command"))?
        {
            Rewrite::Unchanged => {}
            Rewrite::Done(new) => edits.push((offset, region, new)),
            Rewrite::NoRoom { needed, available } => no_room = Some((needed, available)),
        }
    }
    drop(file);

    if let Some((needed, available)) = no_room {
        install_name_tool(path, &changes, needed, available)?;
        return Ok(MachOOutcome {
            changed: true,
            needs_signing: true,
            used_install_name_tool: true,
        });
    }
    if edits.is_empty() {
        return Ok(MachOOutcome::default());
    }
    crate::with_writable(path, || {
        let file = OpenOptions::new().write(true).open(path)?;
        for (offset, old, new) in &edits {
            crate::write_changed(&file, *offset, old, new)?;
        }
        Ok(())
    })?;
    Ok(MachOOutcome {
        changed: true,
        needs_signing: true,
        used_install_name_tool: false,
    })
}

/// Rewrites the paths in one thin little-endian image. `region` is the Mach-O header followed
/// by `sizeofcmds` bytes of load commands; `image_len` bounds growth when the image has no
/// section data. Returns `None` when a load command is malformed.
fn rewrite_image(
    region: &[u8],
    image_len: u64,
    edit: &mut dyn FnMut(u32, PathCmd, &[u8]) -> PathEdit,
    changes: &mut Vec<PathChange>,
) -> Option<Rewrite> {
    let is64 = get_uint(region, 0, 4, true)? == 0xfeed_facf;
    let (header_len, align) = if is64 { (32, 8) } else { (28, 4) };
    let ncmds = get_uint(region, 16, 4, true)?;
    let filetype = get_uint(region, 12, 4, true)? as u32;
    let mut removed = 0u64;
    let mut out = Vec::with_capacity(region.len() + 512);
    out.extend_from_slice(region.get(..header_len)?);
    let mut limit = image_len;
    let mut changed = false;
    let mut at = header_len;
    for _ in 0..ncmds {
        let cmd = get_uint(region, at, 4, true)? as u32;
        let size = get_uint(region, at + 4, 4, true)? as usize;
        let lc = region
            .get(at..at.checked_add(size)?)
            .filter(|_| size >= 8)?;
        at += size;
        match cmd {
            LC_SEGMENT_64 | LC_SEGMENT => {
                // Field offsets: fileoff, filesize, nsects, first section, section size,
                // section offset, section flags.
                let (fileoff, filesize, nsects, first, sect_len, sect_off, sect_flags, word) =
                    if is64 {
                        (40, 48, 64, 72, 80, 48, 64, 8)
                    } else {
                        (32, 36, 48, 56, 68, 40, 56, 4)
                    };
                let seg_off = get_uint(lc, fileoff, word, true)?;
                if seg_off > 0 && get_uint(lc, filesize, word, true)? > 0 {
                    limit = limit.min(seg_off);
                }
                for i in 0..get_uint(lc, nsects, 4, true)? as usize {
                    let sect = first + i * sect_len;
                    let data_off = get_uint(lc, sect + sect_off, 4, true)?;
                    let kind = get_uint(lc, sect + sect_flags, 4, true)? & 0xff;
                    // Zero-fill sections (S_ZEROFILL, S_GB_ZEROFILL, S_THREAD_LOCAL_ZEROFILL)
                    // have no file data.
                    if data_off != 0 && !matches!(kind, 0x1 | 0xc | 0x12) {
                        limit = limit.min(data_off);
                    }
                }
            }
            LC_ID_DYLIB | LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB
            | LC_LAZY_LOAD_DYLIB | LC_LOAD_UPWARD_DYLIB | LC_RPATH => {
                let name_off = get_uint(lc, 8, 4, true)? as usize;
                let raw = lc.get(name_off..).filter(|_| name_off >= 12)?;
                let old = &raw[..memchr::memchr(0, raw).unwrap_or(raw.len())];
                let kind = match cmd {
                    LC_ID_DYLIB => PathCmd::Id,
                    LC_RPATH => PathCmd::Rpath,
                    _ => PathCmd::Load,
                };
                let decision = edit(filetype, kind, old);
                if decision == PathEdit::Delete && kind == PathCmd::Rpath {
                    changes.push(PathChange {
                        cmd,
                        old: old.to_vec(),
                        new: Vec::new(),
                    });
                    removed += 1;
                    changed = true;
                    continue;
                }
                if let PathEdit::Replace(new) = decision.clone()
                    && new != old
                {
                    let new_size = if name_off + new.len() < size {
                        size
                    } else {
                        (name_off + new.len() + 1).next_multiple_of(align)
                    };
                    let start = out.len();
                    out.extend_from_slice(&lc[..name_off]);
                    out.extend_from_slice(&new);
                    out.resize(start + new_size, 0);
                    put_uint(&mut out, start + 4, 4, true, new_size as u64)?;
                    changes.push(PathChange {
                        cmd,
                        old: old.to_vec(),
                        new,
                    });
                    changed = true;
                    continue;
                }
            }
            _ => {}
        }
        out.extend_from_slice(lc);
    }
    if !changed {
        return Some(Rewrite::Unchanged);
    }
    out.extend_from_slice(region.get(at..)?);
    let sizeofcmds = (out.len() - header_len) as u64;
    put_uint(&mut out, 20, 4, true, sizeofcmds)?;
    put_uint(&mut out, 16, 4, true, ncmds - removed)?;
    // Removed commands leave zeros where they were (header padding).
    if out.len() < region.len() {
        out.resize(region.len(), 0);
    }
    if out.len() as u64 > limit {
        return Some(Rewrite::NoRoom {
            needed: out.len() as u64,
            available: limit,
        });
    }
    Some(Rewrite::Done(out))
}

/// Fallback when the header padding is too small: one `install_name_tool` run with every
/// change of the file (`-id`, `-change`, `-rpath`).
fn install_name_tool(
    path: &Path,
    changes: &[PathChange],
    needed: u64,
    available: u64,
) -> io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other(format!(
            "{}: the relocated load commands need {needed} bytes but the header padding has room for \
             {available}, and install_name_tool is only available on macOS. Relocate this keg on macOS \
             or use a shorter prefix",
            path.display()
        )));
    }
    let mut args: Vec<&OsStr> = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        // Fat files repeat the same change once per slice.
        if changes[..i]
            .iter()
            .any(|seen| seen.cmd == change.cmd && seen.old == change.old)
        {
            continue;
        }
        let (old, new) = (
            OsStr::from_bytes(&change.old),
            OsStr::from_bytes(&change.new),
        );
        match change.cmd {
            LC_ID_DYLIB => args.extend([OsStr::new("-id"), new]),
            LC_RPATH if change.new.is_empty() => args.extend([OsStr::new("-delete_rpath"), old]),
            LC_RPATH => args.extend([OsStr::new("-rpath"), old, new]),
            _ => args.extend([OsStr::new("-change"), old, new]),
        }
    }
    let output = crate::with_writable(path, || {
        Command::new("/usr/bin/install_name_tool")
            .args(&args)
            .arg(path)
            .output()
    })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "install_name_tool could not relocate {}: {}. The new paths need {needed} bytes of load \
             commands but the header padding ends at byte {available}; install into a shorter prefix \
             or use a bottle linked with -headerpad_max_install_names",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn relocate_edit(repl: &Replacements, old: &[u8]) -> PathEdit {
        repl.relocate_prefix(old)
            .map_or(PathEdit::Keep, PathEdit::Replace)
    }

    #[test]
    fn edits_reads_and_deletes_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib");
        fs::write(&path, image(1024, 96)).unwrap();
        let mut seen = Vec::new();
        let outcome = edit_macho_file(&path, &mut |_, kind, old| {
            seen.push((kind, String::from_utf8_lossy(old).into_owned()));
            PathEdit::Keep
        })
        .unwrap();
        assert!(!outcome.changed);
        let rpaths = seen
            .iter()
            .filter(|(kind, _)| *kind == PathCmd::Rpath)
            .count();
        assert!(rpaths > 0, "{seen:?}");
        let before = paths(&fs::read(&path).unwrap()).len();
        let outcome = edit_macho_file(&path, &mut |_, kind, _| {
            if kind == PathCmd::Rpath {
                PathEdit::Delete
            } else {
                PathEdit::Replace(b"/new/name".to_vec())
            }
        })
        .unwrap();
        assert!(outcome.changed);
        let after = paths(&fs::read(&path).unwrap());
        assert_eq!(after.len(), before - rpaths);
        assert!(
            after.iter().all(|(_, name)| name == "/new/name"),
            "{after:?}"
        );
    }

    fn repl(prefix: &str) -> Replacements {
        Replacements::new(vec![
            ("@@HOMEBREW_PREFIX@@".into(), prefix.into()),
            ("@@HOMEBREW_CELLAR@@".into(), format!("{prefix}/Cellar")),
        ])
    }

    fn path_cmd(cmd: u32, name: &str, size: usize) -> Vec<u8> {
        let name_off = if cmd == LC_RPATH { 12 } else { 24 };
        let mut lc = vec![0u8; size];
        lc[0..4].copy_from_slice(&cmd.to_le_bytes());
        lc[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        lc[8..12].copy_from_slice(&(name_off as u32).to_le_bytes());
        lc[name_off..name_off + name.len()].copy_from_slice(name.as_bytes());
        lc
    }

    /// A 64-bit image: header, `__TEXT` segment with one `__text` section whose data starts at
    /// `text_off`, an `LC_ID_DYLIB`, an `LC_LOAD_DYLIB`, an `LC_RPATH`, then zero padding up
    /// to `text_off` and 16 bytes of "code".
    fn image(text_off: usize, id_size: usize) -> Vec<u8> {
        let mut seg = vec![0u8; 72 + 80];
        seg[0..4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        seg[4..8].copy_from_slice(&152u32.to_le_bytes());
        seg[8..14].copy_from_slice(b"__TEXT");
        seg[48..56].copy_from_slice(&((text_off + 16) as u64).to_le_bytes()); // filesize
        seg[64..68].copy_from_slice(&1u32.to_le_bytes()); // nsects
        seg[72..78].copy_from_slice(b"__text");
        seg[72 + 48..72 + 52].copy_from_slice(&(text_off as u32).to_le_bytes());
        let cmds = [
            seg,
            path_cmd(
                LC_ID_DYLIB,
                "@@HOMEBREW_PREFIX@@/opt/foo/lib/libfoo.1.dylib",
                id_size,
            ),
            path_cmd(
                LC_LOAD_DYLIB,
                "@@HOMEBREW_CELLAR@@/bar/2.0/lib/libbar.dylib",
                72,
            ),
            path_cmd(LC_RPATH, "@@HOMEBREW_PREFIX@@/lib", 40),
            path_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib", 56),
        ]
        .concat();
        let mut out = vec![0u8; 32];
        out[0..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        out[4..8].copy_from_slice(&0x0100_000c_u32.to_le_bytes()); // arm64
        out[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        out[16..20].copy_from_slice(&5u32.to_le_bytes());
        out[20..24].copy_from_slice(&(cmds.len() as u32).to_le_bytes());
        out.extend_from_slice(&cmds);
        out.resize(text_off, 0);
        out.extend_from_slice(&[0xaa; 16]);
        out
    }

    /// Reads (cmd, path) of every path-carrying command, independently of the code under test.
    fn paths(image: &[u8]) -> Vec<(u32, String)> {
        let ncmds = u32::from_le_bytes(image[16..20].try_into().unwrap());
        let mut at = 32;
        let mut out = Vec::new();
        for _ in 0..ncmds {
            let cmd = u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
            let size = u32::from_le_bytes(image[at + 4..at + 8].try_into().unwrap()) as usize;
            assert_eq!(size % 8, 0, "cmdsize must stay 8-aligned");
            if cmd != LC_SEGMENT_64 {
                let off = u32::from_le_bytes(image[at + 8..at + 12].try_into().unwrap()) as usize;
                let s = &image[at + off..at + size];
                out.push((
                    cmd,
                    String::from_utf8(s[..s.iter().position(|&b| b == 0).unwrap()].to_vec())
                        .unwrap(),
                ));
            }
            at += size;
        }
        out
    }

    fn relocate(bytes: &[u8], prefix: &str) -> (MachOOutcome, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libfoo.dylib");
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let outcome = relocate_macho_file(&path, &repl(prefix)).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o444
        );
        (outcome, fs::read(&path).unwrap())
    }

    #[test]
    fn rewrites_in_place_when_paths_fit() {
        let input = image(1024, 96);
        let (outcome, out) = relocate(&input, "/opt/hb");
        assert_eq!(
            outcome,
            MachOOutcome {
                changed: true,
                needs_signing: true,
                used_install_name_tool: false
            }
        );
        assert_eq!(out.len(), input.len());
        assert_eq!(out[16..24], input[16..24], "ncmds and sizeofcmds unchanged");
        assert_eq!(
            paths(&out),
            [
                (
                    LC_ID_DYLIB,
                    "/opt/hb/opt/foo/lib/libfoo.1.dylib".to_string()
                ),
                (
                    LC_LOAD_DYLIB,
                    "/opt/hb/Cellar/bar/2.0/lib/libbar.dylib".to_string()
                ),
                (LC_RPATH, "/opt/hb/lib".to_string()),
                (LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib".to_string()),
            ]
        );
        // Second run: nothing to do.
        let (again, same) = relocate(&out, "/opt/hb");
        assert_eq!(again, MachOOutcome::default());
        assert_eq!(same, out);
    }

    #[test]
    fn grows_load_commands_into_header_padding() {
        let input = image(2048, 72);
        let prefix = "/private/tmp/a/rather/long/prefix/for/growth";
        let (outcome, out) = relocate(&input, prefix);
        assert!(outcome.changed && !outcome.used_install_name_tool);
        assert_eq!(out.len(), input.len());
        assert_eq!(out[2048..], input[2048..], "section data untouched");
        let got = paths(&out);
        assert_eq!(got[0].1, format!("{prefix}/opt/foo/lib/libfoo.1.dylib"));
        assert_eq!(
            got[1].1,
            format!("{prefix}/Cellar/bar/2.0/lib/libbar.dylib")
        );
        assert_eq!(got[2].1, format!("{prefix}/lib"));
        assert_eq!(got[3].1, "/usr/lib/libSystem.B.dylib");
        let sizeofcmds = u32::from_le_bytes(out[20..24].try_into().unwrap()) as usize;
        assert!(sizeofcmds > u32::from_le_bytes(input[20..24].try_into().unwrap()) as usize);
        assert!(32 + sizeofcmds <= 2048);
    }

    #[test]
    fn reports_no_room_when_padding_is_exhausted() {
        let input = image(1024, 72);
        let sizeofcmds = u32::from_le_bytes(input[20..24].try_into().unwrap()) as usize;
        let tight = image(32 + sizeofcmds, 72);
        let region = &tight[..32 + sizeofcmds];
        let mut changes = Vec::new();
        let result = rewrite_image(
            region,
            tight.len() as u64,
            &mut |_, _, old| relocate_edit(&repl("/a/much/longer/prefix"), old),
            &mut changes,
        )
        .unwrap();
        assert_eq!(
            result,
            Rewrite::NoRoom {
                needed: 32 + sizeofcmds as u64 + 16,
                available: 32 + sizeofcmds as u64
            }
        );
        assert_eq!(changes.len(), 3);
    }

    #[test]
    fn relocates_every_fat_slice() {
        let slice = image(1024, 96);
        let mut fat = vec![0u8; 4096];
        fat[0..4].copy_from_slice(&0xcafe_babe_u32.to_be_bytes());
        fat[4..8].copy_from_slice(&2u32.to_be_bytes());
        for (i, offset) in [4096u32, 8192].into_iter().enumerate() {
            let entry = 8 + i * 20;
            fat[entry + 8..entry + 12].copy_from_slice(&offset.to_be_bytes());
            fat[entry + 12..entry + 16].copy_from_slice(&(slice.len() as u32).to_be_bytes());
            fat.resize(offset as usize, 0);
            fat.extend_from_slice(&slice);
        }
        let (outcome, out) = relocate(&fat, "/opt/hb");
        assert!(outcome.changed);
        for offset in [4096, 8192] {
            assert_eq!(paths(&out[offset..])[2].1, "/opt/hb/lib");
        }
    }

    #[test]
    fn malformed_input_is_an_invalid_data_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad");
        let mut bad = image(1024, 96);
        bad[32 + 4..32 + 8].copy_from_slice(&0xffff_u32.to_le_bytes()); // cmdsize past the end
        for bytes in [
            &bad[..],
            &bad[..20],
            &[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1, 0, 0],
        ] {
            fs::write(&path, bytes).unwrap();
            let err = relocate_macho_file(&path, &repl("/p")).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        }
        // Garbage never panics.
        for seed in 0..200u32 {
            let mut junk = image(1024, 96);
            for (i, byte) in junk.iter_mut().enumerate().skip(16).take(300) {
                *byte ^= (seed.wrapping_mul(2_654_435_761).rotate_left(i as u32 % 31) & 0xff) as u8;
            }
            let mut changes = Vec::new();
            let _ = rewrite_image(
                &junk[..1024],
                1024,
                &mut |_, _, old| relocate_edit(&repl("/a/long/prefix/x"), old),
                &mut changes,
            );
        }
    }
}
