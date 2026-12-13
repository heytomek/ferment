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

/// Reject a path whose parent directories include a symlink this archive
/// created, so no entry is written (or linked) through a symlink that could
/// point outside the extraction root.
fn check_no_symlink_parent(
    path: &Path,
    symlinks: &std::collections::HashSet<PathBuf>,
) -> Result<()> {
    let mut prefix = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        prefix.push(component);
        if components.peek().is_some() && symlinks.contains(&prefix) {
            bail!(
                "the archive writes {} through its own symlink {}. The download may be corrupt or malicious; run `fm cleanup` and try again",
                path.display(),
                prefix.display()
            );
        }
    }
    Ok(())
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
    let finders: Vec<memchr::memmem::Finder<'_>> =
        needles.iter().map(memchr::memmem::Finder::new).collect();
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
    let mut symlinks: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for entry in archive.entries().context("read the tar archive")? {
        let mut entry = entry.context("read a tar entry")?;
        let relative = safe_relative(&entry.path().context("read a tar entry path")?)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        check_no_symlink_parent(&relative, &symlinks)?;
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
                symlinks.insert(relative.clone());
                std::os::unix::fs::symlink(&link, &target)
                    .with_context(|| format!("create the symlink {}", target.display()))?;
            }
            tar::EntryType::Link => {
                let link = entry
                    .link_name()
                    .context("read a hard link target")?
                    .context("a hard link entry has no target")?
                    .into_owned();
                let link_relative = safe_relative(&link)?;
                check_no_symlink_parent(&link_relative, &symlinks)?;
                let source = root.join(link_relative);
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

/// Inflate a whole gzip member with libdeflate (about twice zlib's speed),
/// sizing the output from the gzip trailer and growing it if that was wrong
/// (the trailer stores the size modulo 4 GiB).
fn inflate_gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let hint = bytes
        .len()
        .checked_sub(4)
        .and_then(|at| bytes.get(at..))
        .and_then(|tail| tail.try_into().ok())
        .map_or(0, |tail: [u8; 4]| u32::from_le_bytes(tail) as usize);
    let mut capacity = hint.max(bytes.len() * 3).max(4096);
    let mut decompressor = libdeflater::Decompressor::new();
    loop {
        let mut out = vec![0u8; capacity];
        match decompressor.gzip_decompress(bytes, &mut out) {
            Ok(written) => {
                out.truncate(written);
                return Ok(out);
            }
            Err(libdeflater::DecompressionError::InsufficientSpace) if capacity < (1 << 34) => {
                capacity *= 2
            }
            Err(_) => {
                // Multi-member or otherwise unusual gzip: let flate2 handle it.
                let mut out = Vec::with_capacity(capacity);
                flate2::read::MultiGzDecoder::new(bytes)
                    .read_to_end(&mut out)
                    .context("decompress the gzip archive")?;
                return Ok(out);
            }
        }
    }
}

/// One tar member, collected before any file is written.
enum Member<'a> {
    File {
        path: PathBuf,
        data: &'a [u8],
        mode: u32,
        mtime: Option<u64>,
    },
    Symlink {
        path: PathBuf,
        target: PathBuf,
    },
    HardLink {
        path: PathBuf,
        source: PathBuf,
    },
}

/// Extract an in-memory tar archive, writing regular files in parallel.
pub fn untar_memory(
    data: &[u8],
    root: &Path,
    needles: &[&[u8]],
    with_magic: bool,
) -> Result<Unpacked> {
    use rayon::prelude::*;
    let mut members = Vec::new();
    let mut dirs: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let mut archive = tar::Archive::new(data);
    for entry in archive.entries().context("read the tar archive")? {
        let entry = entry.context("read a tar entry")?;
        let relative = safe_relative(&entry.path().context("read a tar entry path")?)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let header = entry.header();
        if let Some(parent) = relative.parent() {
            dirs.insert(parent.to_path_buf());
        }
        match header.entry_type() {
            tar::EntryType::Directory => {
                dirs.insert(relative);
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let start =
                    usize::try_from(entry.raw_file_position()).context("tar entry offset")?;
                let len = usize::try_from(entry.size()).context("tar entry size")?;
                let data = data.get(start..start + len).context(
                    "a tar entry runs past the end of the archive; the download is corrupt",
                )?;
                members.push(Member::File {
                    path: relative,
                    data,
                    mode: header.mode().unwrap_or(0o644) & 0o7777,
                    mtime: header.mtime().ok(),
                });
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name()
                    .context("read a symlink target")?
                    .context("a symlink entry has no target")?
                    .into_owned();
                members.push(Member::Symlink {
                    path: relative,
                    target,
                });
            }
            tar::EntryType::Link => {
                let source = entry
                    .link_name()
                    .context("read a hard link target")?
                    .context("a hard link entry has no target")?;
                members.push(Member::HardLink {
                    path: relative,
                    source: safe_relative(&source)?,
                });
            }
            _ => {}
        }
    }
    // Files and directories are created before any symlink, but reject
    // archives that place entries under their own symlinks all the same.
    let symlinks: std::collections::HashSet<PathBuf> = members
        .iter()
        .filter_map(|member| match member {
            Member::Symlink { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    for member in &members {
        match member {
            Member::File { path, .. } | Member::Symlink { path, .. } => {
                check_no_symlink_parent(path, &symlinks)?
            }
            Member::HardLink { path, source } => {
                check_no_symlink_parent(path, &symlinks)?;
                check_no_symlink_parent(source, &symlinks)?;
            }
        }
    }
    for dir in &dirs {
        check_no_symlink_parent(&dir.join("x"), &symlinks)?;
    }
    // Parents sort before children in a BTreeSet, so plain create_dir works.
    fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
    for dir in &dirs {
        match fs::create_dir(root.join(dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(root.join(dir))
                    .with_context(|| format!("create {}", dir.display()))?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", root.join(dir).display()));
            }
        }
    }
    let finders: Vec<memchr::memmem::Finder<'_>> =
        needles.iter().map(memchr::memmem::Finder::new).collect();
    let written: Vec<Option<PathBuf>> = members
        .par_iter()
        .filter_map(|member| match member {
            Member::File {
                path,
                data,
                mode,
                mtime,
            } => Some((path, data, *mode, *mtime)),
            _ => None,
        })
        .map(|(path, data, mode, mtime)| -> Result<Option<PathBuf>> {
            let target = root.join(path);
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(mode | 0o200)
                .open(&target)
                .with_context(|| format!("create {}", target.display()))?;
            file.write_all(data)
                .with_context(|| format!("write {}", target.display()))?;
            if mode & 0o200 == 0 {
                let mut permissions = file.metadata()?.permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, mode);
                file.set_permissions(permissions)?;
            }
            if let Some(mtime) = mtime {
                let _ = file
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime));
            }
            let candidate = (with_magic && is_binary_magic(data))
                || finders.iter().any(|finder| finder.find(data).is_some());
            Ok(candidate.then(|| path.clone()))
        })
        .collect::<Result<_>>()?;
    let mut out = Unpacked {
        files: written.len() as u64,
        candidates: written.into_iter().flatten().collect(),
    };
    for member in &members {
        match member {
            Member::Symlink { path, target } => {
                let link = root.join(path);
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(target, &link)
                    .with_context(|| format!("create the symlink {}", link.display()))?;
            }
            Member::HardLink { path, source } => {
                let link = root.join(path);
                let _ = fs::remove_file(&link);
                fs::hard_link(root.join(source), &link)
                    .with_context(|| format!("create the hard link {}", link.display()))?;
                out.files += 1;
            }
            Member::File { .. } => {}
        }
    }
    out.candidates.sort();
    Ok(out)
}

/// Upper bound on the bytes that in-memory unpacks of cached bottles hold at
/// once (compressed file plus inflated tar). A bottle above it is streamed,
/// and concurrent bottles wait until their share fits.
const MEMORY_BUDGET: u64 = 512 << 20;

/// Bytes currently reserved against `MEMORY_BUDGET`.
static RESERVED: (std::sync::Mutex<u64>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// A share of `MEMORY_BUDGET`, returned on drop.
struct Reservation(u64);

impl Reservation {
    /// Wait until `bytes` fit in the budget. A lone reservation always fits,
    /// so one bottle never waits for itself.
    fn acquire(bytes: u64) -> Reservation {
        let (lock, freed) = &RESERVED;
        let mut reserved = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *reserved > 0 && *reserved + bytes > MEMORY_BUDGET {
            reserved = freed
                .wait(reserved)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *reserved += bytes;
        Reservation(bytes)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let (lock, freed) = &RESERVED;
        let mut reserved = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *reserved -= self.0;
        freed.notify_all();
    }
}

/// Unpack a cached archive into `root` and verify its sha256.
///
/// Bottles that fit in `MEMORY_BUDGET` are read whole, hashed and inflated
/// in parallel (libdeflate), verified, and only then written in parallel, so
/// a mismatch writes nothing. Larger bottles are streamed through the same
/// single-pass extractor as downloads; on a mismatch the caller removes what
/// was written.
pub fn unpack_file(path: &Path, sha256: &str, root: &Path, needles: &[&[u8]]) -> Result<Unpacked> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let compressed = file.metadata()?.len();
    // The gzip trailer holds the inflated size modulo 4 GiB; a wrapped value
    // only makes a huge bottle look small, so also assume at least 3x.
    let mut trailer = [0u8; 4];
    if compressed >= 4 {
        use std::io::{Seek as _, SeekFrom};
        file.seek(SeekFrom::End(-4))?;
        file.read_exact(&mut trailer)?;
        file.seek(SeekFrom::Start(0))?;
    }
    let inflated = u64::from(u32::from_le_bytes(trailer)).max(compressed * 3);
    let cost = compressed + inflated;

    if cost > MEMORY_BUDGET {
        let mut reader = HashingReader::new(io::BufReader::with_capacity(256 << 10, file), None);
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
            bail!(
                "the cached file {} has sha256 {actual}, expected {sha256}. It is corrupt; ferment will download it again",
                path.display()
            );
        }
        return unpacked;
    }

    let _reservation = Reservation::acquire(cost);
    let mut bytes = Vec::with_capacity(compressed as usize);
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    let (actual, tarball) = rayon::join(
        || {
            use sha2::Digest as _;
            Sha256::digest(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        },
        || inflate_gzip(&bytes),
    );
    if actual != sha256 {
        bail!(
            "the cached file {} has sha256 {actual}, expected {sha256}. It is corrupt; ferment will download it again",
            path.display()
        );
    }
    drop(bytes);
    untar_memory(&tarball?, root, needles, true)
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
    fn unpack_file_streams_bottles_over_the_memory_budget_and_checks_their_sha256() {
        use std::io::Write as _;
        let data = tarball(&[
            ("a/1/bin/x", b"@@HOMEBREW_PREFIX@@", 0o555),
            ("a/1/share/y", b"plain", 0o444),
        ]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&data).unwrap();
        let small = encoder.finish().unwrap();
        // A trailer that claims 4 GiB inflated puts the bottle over the
        // budget. The in-memory path checks the trailer and would fail, so
        // success proves the streaming path ran.
        let mut large = small.clone();
        let end = large.len();
        large[end - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("small.tar.gz", &small), ("large.tar.gz", &large)] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            let sha: String = Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let root = dir.path().join(format!("{name}.out"));
            let unpacked = unpack_file(&path, &sha, &root, &[b"@@HOMEBREW_"]).unwrap();
            assert_eq!(
                unpacked.candidates,
                vec![PathBuf::from("a/1/bin/x")],
                "{name}"
            );
            assert_eq!(
                fs::read(root.join("a/1/share/y")).unwrap(),
                b"plain",
                "{name}"
            );
            let error = unpack_file(&path, &"0".repeat(64), &dir.path().join("bad"), &[])
                .unwrap_err()
                .to_string();
            assert!(error.contains("is corrupt"), "{name}: {error}");
        }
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

#[cfg(test)]
mod bench {
    /// `FERMENT_BENCH_BOTTLE=<file.tar.gz> cargo test --release -p ferment-core stage_timings -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark; needs FERMENT_BENCH_BOTTLE"]
    fn stage_timings() {
        use std::io::Read as _;
        let Ok(path) = std::env::var("FERMENT_BENCH_BOTTLE") else {
            return;
        };
        let bytes = std::fs::read(&path).unwrap();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let mut sink = Vec::with_capacity(64 << 20);
            flate2::read::GzDecoder::new(&bytes[..])
                .read_to_end(&mut sink)
                .unwrap();
            let inflate = started.elapsed();
            let started = std::time::Instant::now();
            let _ = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
            let hash = started.elapsed();
            let dir = tempfile::tempdir().unwrap();
            let started = std::time::Instant::now();
            super::untar(&sink[..], dir.path(), &[b"@@HOMEBREW_"], true).unwrap();
            let untar = started.elapsed();
            let dir2 = tempfile::tempdir().unwrap();
            let started = std::time::Instant::now();
            super::unpack_file(
                std::path::Path::new(&path),
                &<sha2::Sha256 as sha2::Digest>::digest(&bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
                dir2.path(),
                &[b"@@HOMEBREW_"],
            )
            .unwrap();
            let total = started.elapsed();
            eprintln!(
                "inflate {inflate:.1?} ({} MB) sha256 {hash:.1?} untar-from-memory {untar:.1?} full {total:.1?}",
                sink.len() >> 20
            );
        }
    }
}

#[cfg(test)]
mod memory_tests {
    #[test]
    fn memory_and_streaming_extraction_agree() {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data, mode) in [
            ("a/1/bin/x", &b"@@HOMEBREW_PREFIX@@"[..], 0o555u32),
            ("a/1/share/y", &b"plain"[..], 0o444),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(mode);
            header.set_cksum();
            builder.append_data(&mut header, path, data).unwrap();
        }
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_cksum();
        builder.append_link(&mut link, "a/1/bin/z", "x").unwrap();
        let data = builder.into_inner().unwrap();
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let streamed = super::untar(&data[..], one.path(), &[b"@@HOMEBREW_"], true).unwrap();
        let memory = super::untar_memory(&data, two.path(), &[b"@@HOMEBREW_"], true).unwrap();
        assert_eq!(streamed.candidates, memory.candidates);
        assert_eq!(
            std::fs::read_link(two.path().join("a/1/bin/z")).unwrap(),
            std::path::Path::new("x")
        );
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(two.path().join("a/1/share/y"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
    }
}

#[cfg(test)]
mod symlink_escape_tests {
    fn escaping_archive() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_cksum();
        builder.append_link(&mut link, "a/1/x", "/tmp").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "a/1/x/escaped", &b"bad"[..])
            .unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn streaming_and_memory_extraction_refuse_writes_through_archive_symlinks() {
        let data = escaping_archive();
        let dir = tempfile::tempdir().unwrap();
        let error = super::untar(&data[..], dir.path(), &[], false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("through its own symlink"), "{error}");
        let dir = tempfile::tempdir().unwrap();
        assert!(super::untar_memory(&data, dir.path(), &[], false).is_err());
        assert!(!std::path::Path::new("/tmp/escaped").exists());
    }
}
