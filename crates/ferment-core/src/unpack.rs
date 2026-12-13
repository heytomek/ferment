//! Streaming tar.gz extraction that hashes, decompresses, writes and scans
//! for relocation candidates in a single pass over the bytes.

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

/// A reader that hashes everything read through it and optionally copies it
/// to a file (the download cache) at the same time.
pub struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    copy: Option<File>,
    pub bytes: u64,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R, copy: Option<File>) -> HashingReader<R> {
        HashingReader {
            inner,
            hasher: Sha256::new(),
            copy,
            bytes: 0,
        }
    }

    /// Read to the end (so trailing bytes after the tar end are hashed too)
    /// and return the hex digest.
    pub fn finish(mut self) -> io::Result<(String, Option<File>)> {
        let mut sink = [0u8; 64 * 1024];
        while self.read(&mut sink)? > 0 {}
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Ok((hex, self.copy))
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        if read > 0 {
            self.hasher.update(&buf[..read]);
            if let Some(file) = &mut self.copy {
                file.write_all(&buf[..read])?;
            }
            self.bytes += read as u64;
        }
        Ok(read)
    }
}

/// What the extractor found.
#[derive(Debug, Default)]
pub struct Unpacked {
    /// Paths (relative to the extraction root) of regular files that contain
    /// one of the needles or start with Mach-O or ELF magic.
    pub candidates: Vec<PathBuf>,
    pub files: u64,
}

fn is_binary_magic(head: &[u8]) -> bool {
    matches!(
        head.get(..4),
        Some(
            [0xcf, 0xfa, 0xed, 0xfe]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xca, 0xfe, 0xba, 0xbf]
                | [0x7f, b'E', b'L', b'F']
        )
    )
}

/// Reject absolute paths and `..` so an archive cannot write outside `root`.
fn safe_relative(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!(
                "the archive contains the unsafe path {} (absolute or with `..`). The download may be corrupt or malicious; run `fm cleanup` and try again",
                path.display()
            ),
        }
    }
    Ok(out)
}

/// Extract a tar stream (already decompressed) into `root`.
///
/// `needles` are byte strings (such as `@@HOMEBREW_`) whose presence marks a
/// file for relocation. `with_magic` also marks every Mach-O/ELF file.
pub fn untar(
    reader: impl Read,
    root: &Path,
    needles: &[&[u8]],
    with_magic: bool,
) -> Result<Unpacked> {
    let finders: Vec<memchr::memmem::Finder<'_>> = needles
        .iter()
        .map(|n| memchr::memmem::Finder::new(n))
        .collect();
    let overlap = needles
        .iter()
        .map(|n| n.len())
        .max()
        .unwrap_or(1)
        .saturating_sub(1);
    let mut archive = tar::Archive::new(reader);
    let mut out = Unpacked::default();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut created_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    created_dirs.insert(root.to_path_buf());

    for entry in archive.entries().context("read the tar archive")? {
        let mut entry = entry.context("read a tar entry")?;
        let relative = safe_relative(&entry.path().context("read a tar entry path")?)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = root.join(&relative);
        let header = entry.header();
        let mode = header.mode().unwrap_or(0o644) & 0o7777;
        let mtime = header.mtime().ok();
        let kind = header.entry_type();
        if let Some(parent) = target.parent()
            && !created_dirs.contains(parent)
        {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
            created_dirs.insert(parent.to_path_buf());
        }
        match kind {
            tar::EntryType::Directory => {
                if created_dirs.insert(target.clone()) {
                    match fs::create_dir(&target) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("create {}", target.display()));
                        }
                    }
                }
                // Directories keep their default mode until the end; a
                // read-only directory would block writing its children.
            }
            tar::EntryType::Symlink => {
                let link = entry
                    .link_name()
                    .context("read a symlink target")?
                    .context("a symlink entry has no target")?
                    .into_owned();
                let _ = fs::remove_file(&target);
                std::os::unix::fs::symlink(&link, &target)
                    .with_context(|| format!("create the symlink {}", target.display()))?;
            }
            tar::EntryType::Link => {
                let link = entry
                    .link_name()
                    .context("read a hard link target")?
                    .context("a hard link entry has no target")?
                    .into_owned();
                let source = root.join(safe_relative(&link)?);
                let _ = fs::remove_file(&target);
                fs::hard_link(&source, &target)
                    .with_context(|| format!("create the hard link {}", target.display()))?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode | 0o200)
                    .open(&target)
                    .with_context(|| format!("create {}", target.display()))?;
                let mut matched = false;
                let mut first = true;
                let mut carry = 0usize;
                loop {
                    let read = entry
                        .read(&mut buffer[carry..])
                        .with_context(|| format!("read {} from the archive", relative.display()))?;
                    if read == 0 {
                        break;
                    }
                    let window = &buffer[..carry + read];
                    if !matched {
                        if first && with_magic && is_binary_magic(window) {
                            matched = true;
                        }
                        if !matched && finders.iter().any(|finder| finder.find(window).is_some()) {
                            matched = true;
                        }
                    }
                    first = false;
                    file.write_all(&buffer[carry..carry + read])
                        .with_context(|| format!("write {}", target.display()))?;
                    // Keep the tail so a needle split across reads is found.
                    let keep = overlap.min(carry + read);
                    buffer.copy_within(carry + read - keep..carry + read, 0);
                    carry = keep;
                }
                if mode & 0o200 == 0 {
                    let mut permissions = file.metadata()?.permissions();
                    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, mode);
                    file.set_permissions(permissions)?;
                }
                if let Some(mtime) = mtime {
                    let _ = file.set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime),
                    );
                }
                out.files += 1;
                if matched {
                    out.candidates.push(relative);
                }
            }
            // Character devices, FIFOs and extension headers do not appear
            // in bottles; skip them rather than fail.
            _ => {}
        }
    }
    Ok(out)
}

/// Open a cached archive, verify its sha256 while extracting, and return
/// the result. On a checksum mismatch the extraction root is removed.
pub fn unpack_file(path: &Path, sha256: &str, root: &Path, needles: &[&[u8]]) -> Result<Unpacked> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = HashingReader::new(io::BufReader::with_capacity(256 * 1024, file), None);
    let unpacked = untar(
        flate2::read::GzDecoder::new(&mut reader),
        root,
        needles,
        true,
    );
    let (actual, _) = reader
        .finish()
        .with_context(|| format!("read {}", path.display()))?;
    if actual != sha256 {
        let _ = fs::remove_dir_all(root);
        bail!(
            "the cached file {} has sha256 {actual}, expected {sha256}. It is corrupt; ferment will download it again",
            path.display()
        );
    }
    unpacked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tarball(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn untar_finds_candidates_and_keeps_modes() {
        let mut big = vec![b'x'; 300 * 1024];
        // Needle split across the 256 KiB read boundary.
        big[256 * 1024 - 5..256 * 1024 + 6].copy_from_slice(b"@@HOMEBREW_");
        let data = tarball(&[
            (
                "foo/1.0/bin/tool",
                b"#!/bin/sh\necho @@HOMEBREW_PREFIX@@\n",
                0o555,
            ),
            ("foo/1.0/share/plain.txt", b"nothing here", 0o444),
            ("foo/1.0/lib/big.dat", &big, 0o644),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let out = untar(&data[..], dir.path(), &[b"@@HOMEBREW_"], true).unwrap();
        let mut found: Vec<_> = out
            .candidates
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, ["foo/1.0/bin/tool", "foo/1.0/lib/big.dat"]);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(dir.path().join("foo/1.0/share/plain.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
        let mtime = fs::metadata(dir.path().join("foo/1.0/bin/tool"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
        );
    }

    #[test]
    fn rejects_parent_paths() {
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        // `append_data` refuses `..`, so write the name directly.
        header.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &b"x"[..]).unwrap();
        let data = builder.into_inner().unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(untar(&data[..], dir.path(), &[], false).is_err());
    }
}
