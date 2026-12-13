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

use sha2::{Digest as _, Sha256};
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

const LC_CODE_SIGNATURE: u32 = 0x1d;
const SUPERBLOB_MAGIC: u32 = 0xfade_0cc0;
const CODEDIRECTORY_MAGIC: u32 = 0xfade_0c02;
const CMS_SLOT: u32 = 0x1_0000;
const HASH_SHA256: u8 = 2;
const HASH_SHA256_TRUNCATED: u8 = 3;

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

/// Recompute the CodeDirectory page hashes of one thin slice. Returns `None`
/// when the slice has no usable ad-hoc signature (unsigned, real CMS
/// signature, SHA-1 hashes, scatter vectors), so the caller can fall back
/// to `codesign`.
fn rehash_slice(slice: &[u8], slice_offset: u64, patches: &mut Vec<Patch>) -> Option<()> {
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
            return None; // scatter vectors are not used by bottles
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
        // Only write when something changed.
        let current = slice.get(slots_start..slots_start + hashes.len())?;
        if current != hashes.as_slice() {
            patches.push((slice_offset + slots_start as u64, hashes));
        }
    }
    Some(())
}

/// Re-hash the ad-hoc signature of `path` in place. Returns `Ok(true)` when
/// every slice now has a valid signature, `Ok(false)` when the file needs
/// `codesign` instead (no signature, a real signature, or an unsupported
/// layout). The file is written only when all slices could be handled.
pub fn rehash_in_place(path: &Path) -> io::Result<bool> {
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
                let (Ok(start), Ok(len)) = (usize::try_from(offset), usize::try_from(size)) else {
                    return false;
                };
                data.get(start..start + len)
                    .and_then(|slice| rehash_slice(slice, offset, &mut patches))
                    .is_some()
            })
        }
        _ => rehash_slice(&data, 0, &mut patches).is_some(),
    };
    if !handled {
        return Ok(false);
    }
    if patches.is_empty() {
        return Ok(true);
    }
    // Read-only files (`-r-xr-xr-x` in bottles) get owner write briefly.
    use std::os::unix::fs::PermissionsExt as _;
    let original = std::fs::metadata(path)?.permissions();
    let writable = original.mode() & 0o200 != 0;
    if !writable {
        std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(original.mode() | 0o200),
        )?;
    }
    let result = (|| {
        let file = OpenOptions::new().write(true).open(path)?;
        for (offset, bytes) in &patches {
            file.write_all_at(bytes, *offset)?;
        }
        Ok(())
    })();
    if !writable {
        std::fs::set_permissions(path, original)?;
    }
    result.map(|()| true)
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
}
