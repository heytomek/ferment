//! Repair an existing ad-hoc code signature in place after relocation.
//!
//! Relocation edits load commands and path strings but never changes a
//! file's size, so an existing ad-hoc signature keeps its layout: the same
//! code limit, page count and special slots. Only the page hashes of the
//! CodeDirectory go stale. Recomputing them in Rust gives the same signature
//! `codesign --sign - --force --preserve-metadata=...` would write, without
//! starting a process (about 38 ms per file on Apple Silicon).
//!
//! Layout (all signature fields are big-endian; Mach-O headers little-endian):
//! `LC_CODE_SIGNATURE` points at a SuperBlob (`0xfade0cc0`) whose index lists
//! blobs; each CodeDirectory (`0xfade0c02`) stores `nCodeSlots` hashes of the
//! `1 << pageSize`-byte pages of the slice up to `codeLimit`. A CMS blob
//! (slot `0x10000`) with content means a real (non ad-hoc) signature, which
//! this module leaves to `codesign`.
//!
//! Only the headers, the load commands and the signature blob are read into
//! memory; the code is hashed through one 64 KiB buffer, so memory does not
//! grow with the size of the binary.

use sha2::{Digest as _, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

const LC_CODE_SIGNATURE: u32 = 0x1d;
const SUPERBLOB_MAGIC: u32 = 0xfade_0cc0;
const CODEDIRECTORY_MAGIC: u32 = 0xfade_0c02;
const CMS_SLOT: u32 = 0x1_0000;
const HASH_SHA256: u8 = 2;
const HASH_SHA256_TRUNCATED: u8 = 3;

/// Bytes of code hashed per read (rounded up to one page when pages are larger). Larger
/// reads were not faster on libLLVM.dylib (125 MB), but cost about 1 MiB of memory per
/// thread at 1 MiB.
const HASH_CHUNK: usize = 1 << 16;

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn le32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// One hash slot to write: file offset and new bytes.
type Patch = (u64, Vec<u8>);

/// A byte range of the open file: the whole file, or one architecture of a fat file.
/// Reads outside the range give `None`. An I/O error also gives `None` and is kept in
/// `error`, so the caller can tell "no usable signature" from a failed read.
struct Slice<'a> {
    file: &'a File,
    offset: u64,
    len: u64,
    error: Option<io::Error>,
}

impl Slice<'_> {
    fn read_into(&mut self, at: u64, out: &mut [u8]) -> Option<()> {
        if at.checked_add(out.len() as u64)? > self.len {
            return None;
        }
        self.file
            .read_exact_at(out, self.offset + at)
            .map_err(|e| self.error = Some(e))
            .ok()
    }

    fn read(&mut self, at: u64, len: usize) -> Option<Vec<u8>> {
        if at.checked_add(len as u64)? > self.len {
            return None;
        }
        let mut out = vec![0; len];
        self.read_into(at, &mut out)?;
        Some(out)
    }
}

/// Recompute the CodeDirectory page hashes of one thin slice. Returns `None`
/// when the slice has no usable ad-hoc signature (unsigned, real CMS
/// signature, SHA-1 hashes, scatter vectors), so the caller can fall back
/// to `codesign`. Code pages are read `chunk` bytes at a time into `buf`.
fn rehash_slice(
    slice: &mut Slice<'_>,
    chunk: usize,
    buf: &mut Vec<u8>,
    patches: &mut Vec<Patch>,
) -> Option<()> {
    let header = slice.read(0, slice.len.min(32) as usize)?;
    let header_len = match le32(&header, 0)? {
        0xfeed_facf => 32,
        0xfeed_face => 28,
        _ => return None,
    };
    let ncmds = le32(&header, 16)? as usize;
    let commands = slice.read(0, header_len + le32(&header, 20)? as usize)?;
    let mut at = header_len;
    let mut signature = None;
    for _ in 0..ncmds {
        let cmd = le32(&commands, at)?;
        let cmdsize = le32(&commands, at + 4)? as usize;
        if cmd == LC_CODE_SIGNATURE {
            signature = Some((le32(&commands, at + 8)?, le32(&commands, at + 12)?));
        }
        if cmdsize < 8 {
            return None;
        }
        at += cmdsize;
    }
    let (dataoff, datasize) = signature?;
    let blob = slice.read(u64::from(dataoff), datasize as usize)?;
    if be32(&blob, 0)? != SUPERBLOB_MAGIC {
        return None;
    }
    let count = be32(&blob, 8)? as usize;
    let mut directories = Vec::new();
    for entry in 0..count {
        let kind = be32(&blob, 12 + entry * 8)?;
        let offset = be32(&blob, 16 + entry * 8)? as usize;
        let magic = be32(&blob, offset)?;
        let length = be32(&blob, offset + 4)? as usize;
        if kind == CMS_SLOT && length > 8 {
            return None;
        }
        if magic == CODEDIRECTORY_MAGIC {
            directories.push(offset);
        }
    }
    if directories.is_empty() {
        return None;
    }
    for cd in directories {
        let version = be32(&blob, cd + 8)?;
        let hash_offset = be32(&blob, cd + 16)? as usize;
        let code_slots = be32(&blob, cd + 28)? as usize;
        let mut code_limit = u64::from(be32(&blob, cd + 32)?);
        let hash_size = *blob.get(cd + 36)? as usize;
        let hash_type = *blob.get(cd + 37)?;
        let page_shift = *blob.get(cd + 39)?;
        if version >= 0x20100 && be32(&blob, cd + 44)? != 0 {
            return None; // scatter vectors are not used by bottles
        }
        if version >= 0x20300 {
            let limit64 = be64(&blob, cd + 56)?;
            if limit64 != 0 {
                code_limit = limit64;
            }
        }
        if !matches!(hash_type, HASH_SHA256 | HASH_SHA256_TRUNCATED)
            || hash_size > 32
            || page_shift == 0
            || page_shift > 20
        {
            return None;
        }
        let page = 1usize << page_shift;
        if code_limit > slice.len || code_slots as u64 != code_limit.div_ceil(page as u64) {
            return None;
        }
        let slots = cd + hash_offset;
        let current = blob.get(slots..slots.checked_add(code_slots * hash_size)?)?;
        let mut hashes = Vec::with_capacity(current.len());
        // A whole number of pages per read (`page` is a power of two).
        let step = chunk.max(page) & !(page - 1);
        let mut start = 0;
        while start < code_limit {
            let len = (step as u64).min(code_limit - start) as usize;
            buf.resize(len, 0);
            slice.read_into(start, &mut buf[..len])?;
            for page_bytes in buf[..len].chunks(page) {
                hashes.extend_from_slice(&Sha256::digest(page_bytes)[..hash_size]);
            }
            start += len as u64;
        }
        // Only write when something changed.
        if current != hashes.as_slice() {
            patches.push((slice.offset + u64::from(dataoff) + slots as u64, hashes));
        }
    }
    Some(())
}

/// Re-hash the ad-hoc signature of `path` in place. Returns `Ok(true)` when
/// every slice now has a valid signature, `Ok(false)` when the file needs
/// `codesign` instead (no signature, a real signature, or an unsupported
/// layout). The file is written only when all slices could be handled.
pub fn rehash_in_place(path: &Path) -> io::Result<bool> {
    rehash_chunked(path, HASH_CHUNK)
}

/// [`rehash_in_place`] reading `chunk` bytes of code at a time.
fn rehash_chunked(path: &Path, chunk: usize) -> io::Result<bool> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut whole = Slice {
        file: &file,
        offset: 0,
        len: file_len,
        error: None,
    };
    let mut buf = Vec::new();
    let mut patches = Vec::new();
    let head = whole.read(0, file_len.min(8) as usize);
    let handled = match head.as_deref().and_then(|head| be32(head, 0)) {
        Some(magic @ (0xcafe_babe | 0xcafe_babf)) => {
            let wide = magic == 0xcafe_babf;
            let count = head.as_deref().and_then(|head| be32(head, 4)).unwrap_or(0) as usize;
            let entry = if wide { 32 } else { 20 };
            let mut handled = true;
            let table = whole.read(8, count * entry).unwrap_or_default();
            for index in 0..count {
                let at = index * entry;
                let (offset, size) = if wide {
                    (be64(&table, at + 8), be64(&table, at + 16))
                } else {
                    (
                        be32(&table, at + 8).map(u64::from),
                        be32(&table, at + 12).map(u64::from),
                    )
                };
                let mut slice = match (offset, size) {
                    (Some(offset), Some(len))
                        if offset.checked_add(len).is_some_and(|end| end <= file_len) =>
                    {
                        Slice {
                            file: &file,
                            offset,
                            len,
                            error: None,
                        }
                    }
                    _ => {
                        handled = false;
                        break;
                    }
                };
                if rehash_slice(&mut slice, chunk, &mut buf, &mut patches).is_none() {
                    if let Some(e) = slice.error {
                        return Err(e);
                    }
                    handled = false;
                    break;
                }
            }
            handled
        }
        _ => rehash_slice(&mut whole, chunk, &mut buf, &mut patches).is_some(),
    };
    if let Some(e) = whole.error {
        return Err(e);
    }
    if !handled {
        return Ok(false);
    }
    if patches.is_empty() {
        return Ok(true);
    }
    drop(file);
    // Read-only files (`-r-xr-xr-x` in bottles) get owner write briefly.
    crate::with_writable(path, || {
        let file = OpenOptions::new().write(true).open(path)?;
        for (offset, bytes) in &patches {
            file.write_all_at(bytes, *offset)?;
        }
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compile a tiny program (linker-signed ad-hoc), change one byte of its
    /// code, re-hash, and check codesign accepts it and it still runs.
    #[test]
    #[ignore = "needs cc and codesign (macOS)"]
    fn rehashed_binary_verifies_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hello.c");
        std::fs::write(
            &source,
            "#include <stdio.h>\nint main(void){puts(\"hello AAAA\");return 0;}\n",
        )
        .unwrap();
        let exe = dir.path().join("hello");
        assert!(
            std::process::Command::new("cc")
                .arg(&source)
                .arg("-o")
                .arg(&exe)
                .status()
                .unwrap()
                .success()
        );
        let mut bytes = std::fs::read(&exe).unwrap();
        let at = memchr::memmem::find(&bytes, b"AAAA").unwrap();
        bytes[at..at + 4].copy_from_slice(b"BBBB");
        std::fs::write(&exe, &bytes).unwrap();
        let verify = || {
            std::process::Command::new("codesign")
                .arg("--verify")
                .arg("--strict")
                .arg(&exe)
                .status()
                .unwrap()
                .success()
        };
        assert!(!verify(), "the edit must break the signature first");
        assert!(rehash_in_place(&exe).unwrap());
        assert!(verify());
        let output = std::process::Command::new(&exe).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello BBBB\n");
    }

    #[test]
    fn unsigned_or_foreign_files_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        assert!(!rehash_in_place(&path).unwrap());
    }

    /// The whole-file implementation this module used before it streamed, kept as the
    /// reference the bounded version must match byte for byte.
    fn whole_file_rehash(path: &Path) -> io::Result<bool> {
        fn slice_patches(slice: &[u8], slice_offset: u64, patches: &mut Vec<Patch>) -> Option<()> {
            let header_len = match le32(slice, 0)? {
                0xfeed_facf => 32,
                0xfeed_face => 28,
                _ => return None,
            };
            let ncmds = le32(slice, 16)? as usize;
            let mut at = header_len;
            let mut signature = None;
            for _ in 0..ncmds {
                let cmd = le32(slice, at)?;
                let cmdsize = le32(slice, at + 4)? as usize;
                if cmd == LC_CODE_SIGNATURE {
                    signature = Some((
                        le32(slice, at + 8)? as usize,
                        le32(slice, at + 12)? as usize,
                    ));
                }
                if cmdsize < 8 {
                    return None;
                }
                at += cmdsize;
            }
            let (dataoff, datasize) = signature?;
            let blob = slice.get(dataoff..dataoff.checked_add(datasize)?)?;
            if be32(blob, 0)? != SUPERBLOB_MAGIC {
                return None;
            }
            let count = be32(blob, 8)? as usize;
            let mut directories = Vec::new();
            for entry in 0..count {
                let kind = be32(blob, 12 + entry * 8)?;
                let offset = be32(blob, 16 + entry * 8)? as usize;
                let magic = be32(blob, offset)?;
                let length = be32(blob, offset + 4)? as usize;
                if kind == CMS_SLOT && length > 8 {
                    return None;
                }
                if magic == CODEDIRECTORY_MAGIC {
                    directories.push(offset);
                }
            }
            if directories.is_empty() {
                return None;
            }
            for cd in directories {
                let version = be32(blob, cd + 8)?;
                let hash_offset = be32(blob, cd + 16)? as usize;
                let code_slots = be32(blob, cd + 28)? as usize;
                let mut code_limit = be32(blob, cd + 32)? as u64;
                let hash_size = *blob.get(cd + 36)? as usize;
                let hash_type = *blob.get(cd + 37)?;
                let page_shift = *blob.get(cd + 39)?;
                if version >= 0x20100 && be32(blob, cd + 44)? != 0 {
                    return None;
                }
                if version >= 0x20300 {
                    let limit64 = be64(blob, cd + 56)?;
                    if limit64 != 0 {
                        code_limit = limit64;
                    }
                }
                if !matches!(hash_type, HASH_SHA256 | HASH_SHA256_TRUNCATED)
                    || hash_size > 32
                    || page_shift == 0
                    || page_shift > 20
                {
                    return None;
                }
                let page = 1usize << page_shift;
                let code_limit = usize::try_from(code_limit).ok()?;
                if code_limit > slice.len() || code_slots != code_limit.div_ceil(page) {
                    return None;
                }
                let slots_start = dataoff + cd + hash_offset;
                let mut hashes = Vec::with_capacity(code_slots * hash_size);
                for index in 0..code_slots {
                    let start = index * page;
                    let end = (start + page).min(code_limit);
                    let digest = Sha256::digest(&slice[start..end]);
                    hashes.extend_from_slice(&digest[..hash_size]);
                }
                let current = slice.get(slots_start..slots_start + hashes.len())?;
                if current != hashes.as_slice() {
                    patches.push((slice_offset + slots_start as u64, hashes));
                }
            }
            Some(())
        }

        let data = std::fs::read(path)?;
        let mut patches = Vec::new();
        let handled = match be32(&data, 0) {
            Some(magic @ (0xcafe_babe | 0xcafe_babf)) => {
                let wide = magic == 0xcafe_babf;
                let count = be32(&data, 4).unwrap_or(0) as usize;
                (0..count).all(|index| {
                    let (offset, size) = if wide {
                        let at = 8 + index * 32;
                        (be64(&data, at + 8), be64(&data, at + 16))
                    } else {
                        let at = 8 + index * 20;
                        (
                            be32(&data, at + 8).map(u64::from),
                            be32(&data, at + 12).map(u64::from),
                        )
                    };
                    let (Some(offset), Some(size)) = (offset, size) else {
                        return false;
                    };
                    let (start, len) = (offset as usize, size as usize);
                    data.get(start..start + len)
                        .and_then(|slice| slice_patches(slice, offset, &mut patches))
                        .is_some()
                })
            }
            _ => slice_patches(&data, 0, &mut patches).is_some(),
        };
        if !handled {
            return Ok(false);
        }
        let mut out = data;
        for (offset, bytes) in &patches {
            out[*offset as usize..*offset as usize + bytes.len()].copy_from_slice(bytes);
        }
        std::fs::write(path, out)?;
        Ok(true)
    }

    /// Signature layout knobs for [`signed_image`].
    #[derive(Clone, Copy)]
    struct Sig {
        page_shift: u8,
        hash_size: u8,
        /// Store the code limit in the 64-bit field (and 0 in the 32-bit one).
        limit64: bool,
        /// Length of the CMS blob: 8 is an empty (ad-hoc) one.
        cms_len: u32,
    }

    /// A thin 64-bit Mach-O of `code_len` bytes of pseudo-random code followed by an ad-hoc
    /// signature whose page hashes are stale (all zero).
    fn signed_image(code_len: usize, sig: Sig, seed: u32) -> Vec<u8> {
        let page = 1usize << sig.page_shift;
        let slots = code_len.div_ceil(page);
        let hash_offset = 96;
        let cd_len = hash_offset + slots * sig.hash_size as usize;
        let cd_at = 28;
        let cms_at = cd_at + cd_len;
        let blob_len = cms_at + sig.cms_len as usize;

        let mut out = vec![0u8; code_len];
        let mut state = seed | 1;
        for byte in &mut out[48..] {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        out[0..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        out[16..20].copy_from_slice(&1u32.to_le_bytes());
        out[20..24].copy_from_slice(&16u32.to_le_bytes());
        out[32..36].copy_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        out[36..40].copy_from_slice(&16u32.to_le_bytes());
        out[40..44].copy_from_slice(&(code_len as u32).to_le_bytes());
        out[44..48].copy_from_slice(&(blob_len as u32).to_le_bytes());

        let mut blob = vec![0u8; blob_len];
        let mut put =
            |at: usize, value: u32| blob[at..at + 4].copy_from_slice(&value.to_be_bytes());
        put(0, SUPERBLOB_MAGIC);
        put(4, blob_len as u32);
        put(8, 2);
        put(12, 0);
        put(16, cd_at as u32);
        put(20, CMS_SLOT);
        put(24, cms_at as u32);
        put(cd_at, CODEDIRECTORY_MAGIC);
        put(cd_at + 4, cd_len as u32);
        put(cd_at + 8, 0x20400);
        put(cd_at + 12, 2);
        put(cd_at + 16, hash_offset as u32);
        put(cd_at + 20, 88);
        put(cd_at + 28, slots as u32);
        put(cd_at + 32, if sig.limit64 { 0 } else { code_len as u32 });
        put(cms_at, 0xfade_0b01);
        put(cms_at + 4, sig.cms_len);
        blob[cd_at + 36] = sig.hash_size;
        blob[cd_at + 37] = if sig.hash_size == 32 {
            HASH_SHA256
        } else {
            HASH_SHA256_TRUNCATED
        };
        blob[cd_at + 39] = sig.page_shift;
        if sig.limit64 {
            blob[cd_at + 56..cd_at + 64].copy_from_slice(&(code_len as u64).to_be_bytes());
        }
        out.extend_from_slice(&blob);
        out
    }

    /// A fat file (`wide`: 64-bit fat table) holding `slices` at 16 KiB-aligned offsets.
    fn fat(slices: &[Vec<u8>], wide: bool) -> Vec<u8> {
        let entry = if wide { 32 } else { 20 };
        let mut out = vec![0u8; 8 + slices.len() * entry];
        let magic: u32 = if wide { 0xcafe_babf } else { 0xcafe_babe };
        out[0..4].copy_from_slice(&magic.to_be_bytes());
        out[4..8].copy_from_slice(&(slices.len() as u32).to_be_bytes());
        for (index, slice) in slices.iter().enumerate() {
            let offset = out.len().next_multiple_of(1 << 14);
            let at = 8 + index * entry;
            if wide {
                out[at + 8..at + 16].copy_from_slice(&(offset as u64).to_be_bytes());
                out[at + 16..at + 24].copy_from_slice(&(slice.len() as u64).to_be_bytes());
            } else {
                out[at + 8..at + 12].copy_from_slice(&(offset as u32).to_be_bytes());
                out[at + 12..at + 16].copy_from_slice(&(slice.len() as u32).to_be_bytes());
            }
            out.resize(offset, 0);
            out.extend_from_slice(slice);
        }
        out
    }

    /// The bounded version gives the same result and the same bytes as the whole-file
    /// version, for every read size, on thin, fat and fat64 files.
    #[test]
    fn chunked_rehash_matches_whole_file_rehash() {
        let sig = Sig {
            page_shift: 12,
            hash_size: 32,
            limit64: false,
            cms_len: 8,
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("thin, whole pages", signed_image(64 * 4096, sig, 1)),
            (
                "thin, partial last page",
                signed_image(37 * 4096 + 123, sig, 2),
            ),
            (
                "16 KiB pages, truncated hashes",
                signed_image(
                    9 * 16384 + 5,
                    Sig {
                        page_shift: 14,
                        hash_size: 20,
                        ..sig
                    },
                    3,
                ),
            ),
            (
                "64-bit code limit",
                signed_image(
                    3 * 4096 + 1,
                    Sig {
                        limit64: true,
                        ..sig
                    },
                    4,
                ),
            ),
            (
                "fat",
                fat(
                    &[
                        signed_image(5 * 4096 + 7, sig, 5),
                        signed_image(8 * 4096, sig, 6),
                    ],
                    false,
                ),
            ),
            (
                "fat64",
                fat(
                    &[
                        signed_image(4096, sig, 7),
                        signed_image(2 * 4096 + 9, sig, 8),
                    ],
                    true,
                ),
            ),
            (
                "real CMS signature",
                signed_image(
                    4 * 4096,
                    Sig {
                        cms_len: 100,
                        ..sig
                    },
                    9,
                ),
            ),
            (
                "fat with an unsigned slice",
                fat(
                    &[signed_image(4096, sig, 10), vec![0xcf, 0xfa, 0xed, 0xfe]],
                    false,
                ),
            ),
            (
                "truncated",
                signed_image(4 * 4096, sig, 11)[..5000].to_vec(),
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (name, input) in &cases {
            let reference = dir.path().join("reference");
            std::fs::write(&reference, input).unwrap();
            let expected_ok = whole_file_rehash(&reference).unwrap();
            let expected = std::fs::read(&reference).unwrap();
            for chunk in [1, 4096, 5000, 3 * 16384, HASH_CHUNK] {
                let path = dir.path().join("chunked");
                std::fs::write(&path, input).unwrap();
                assert_eq!(
                    rehash_chunked(&path, chunk).unwrap(),
                    expected_ok,
                    "{name}, chunk {chunk}"
                );
                assert!(
                    std::fs::read(&path).unwrap() == expected,
                    "{name}, chunk {chunk}: bytes differ from the whole-file rehash"
                );
                // A second pass finds nothing stale.
                assert_eq!(rehash_chunked(&path, chunk).unwrap(), expected_ok);
                assert!(std::fs::read(&path).unwrap() == expected);
            }
            let falls_back = matches!(
                *name,
                "real CMS signature" | "fat with an unsigned slice" | "truncated"
            );
            assert_eq!(expected_ok, !falls_back, "{name}");
            if expected_ok {
                assert!(
                    &expected != input,
                    "{name}: stale hashes were not rewritten"
                );
            }
        }
    }
}
