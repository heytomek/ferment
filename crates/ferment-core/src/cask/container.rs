//! Extract a cask download into its staged path.
//!
//! The container kind comes from an explicit `container type:`, else from
//! magic bytes, else from the extension, like brew's `UnpackStrategy.detect`.
//! On macOS zip uses `unzip` (or `ditto` for archives with AppleDouble
//! entries); elsewhere it is extracted natively. Tar
//! uses the system `tar`, disk images are attached read-only with `hdiutil`
//! and copied with `ditto`. When an archive holds exactly one file that is
//! itself an archive, that file is extracted too (`extract_nestedly`).

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    Tar,
    Gzip,
    Dmg,
    /// Installer packages and flat files are copied as they are.
    Pkg,
    Xar,
    Naked,
    SevenZip,
}

/// Files at the top of a disk image that are volume metadata, not content.
const DMG_METADATA: [&str; 14] = [
    ".background",
    ".DS_Store",
    ".fseventsd",
    ".Trashes",
    ".VolumeIcon.icns",
    ".Spotlight-V100",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
    ".MobileBackups",
    ".HFS+ Private Directory Data\r",
    "Desktop DB",
    "Desktop DF",
    ".com.apple.timemachine.donotpresent",
    ".com.apple.timemachine.supported",
];

/// The download's name without brew's `<sha256>--` cache prefix.
pub fn display_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.split_once("--") {
        Some((hash, rest))
            if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            rest.to_owned()
        }
        _ => name,
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn looks_like_tar(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains(".tar")
        || [".tgz", ".tbz", ".tbz2", ".txz", ".tzst"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Detect the container kind of `path`.
pub fn detect(path: &Path, explicit: Option<&str>) -> Result<Kind> {
    if let Some(kind) = explicit {
        return Ok(match kind {
            "naked" | "nounzip" => Kind::Naked,
            "zip" => Kind::Zip,
            "dmg" => Kind::Dmg,
            "tar" | "gzip" | "bzip2" | "xz" | "zstd" => Kind::Tar,
            "pkg" => Kind::Pkg,
            "xar" => Kind::Xar,
            "seven_zip" => Kind::SevenZip,
            other => bail!(
                "the cask asks for the container type `{other}`, which this version of ferment cannot extract. Update with `fm self-update` and try again"
            ),
        });
    }
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open the download {}", path.display()))?;
    let mut head = vec![0u8; 512];
    let read = file.read(&mut head)?;
    head.truncate(read);
    let length = file.metadata()?.len();
    let name = display_name(path);
    let ext = extension(Path::new(&name));
    // A UDIF disk image ends with a `koly` trailer. Check it first: bzip2 and
    // lzfse images start with compressor magic (brew checks Dmg before Bzip2).
    if length >= 512 {
        use std::io::{Seek as _, SeekFrom};
        let mut tail = [0u8; 4];
        file.seek(SeekFrom::Start(length - 512))?;
        if file.read_exact(&mut tail).is_ok() && &tail == b"koly" {
            return Ok(Kind::Dmg);
        }
    }
    if head.len() >= 262 && &head[257..262] == b"ustar" {
        return Ok(Kind::Tar);
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        let mut inner = vec![0u8; 512];
        let mut decoder = flate2::read::GzDecoder::new(std::fs::File::open(path)?);
        let mut filled = 0;
        while filled < inner.len() {
            match decoder.read(&mut inner[filled..]) {
                Ok(0) | Err(_) => break,
                Ok(count) => filled += count,
            }
        }
        return Ok(if filled >= 262 && &inner[257..262] == b"ustar" {
            Kind::Tar
        } else {
            Kind::Gzip
        });
    }
    let compressed = head.starts_with(b"BZh")
        || head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0])
        || head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
    if compressed {
        if looks_like_tar(&name) {
            return Ok(Kind::Tar);
        }
        bail!(
            "{name} is a compressed file that is not a tar archive, which this version of ferment cannot extract. Update with `fm self-update` and try again"
        );
    }
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        // brew's Jar and Office strategies keep these files as they are.
        return Ok(
            if matches!(ext.as_str(), "jar" | "docx" | "xlsx" | "pptx") {
                Kind::Naked
            } else {
                Kind::Zip
            },
        );
    }
    if head.starts_with(b"xar!") {
        return Ok(if matches!(ext.as_str(), "pkg" | "mpkg") {
            Kind::Pkg
        } else {
            Kind::Xar
        });
    }
    if head.starts_with(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c]) {
        return Ok(Kind::SevenZip);
    }
    Ok(match ext.as_str() {
        "dmg" => Kind::Dmg,
        "pkg" | "mpkg" => Kind::Pkg,
        _ => Kind::Naked,
    })
}

fn run(command: &mut Command, what: &str) -> Result<std::process::Output> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("start {what}"))?;
    if !output.status.success() {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn children(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut list: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    list.sort();
    Ok(list)
}

/// Move every child of `from` into `to` (same filesystem).
fn move_children(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for child in children(from)? {
        let Some(name) = child.file_name() else {
            continue;
        };
        let target = to.join(name);
        if target.symlink_metadata().is_ok() {
            crate::install::make_writable_and_remove(&target)
                .with_context(|| format!("replace {}", target.display()))?;
        }
        std::fs::rename(&child, &target)
            .with_context(|| format!("move {} to {}", child.display(), target.display()))?;
    }
    Ok(())
}

/// Whether a zip archive has AppleDouble entries, read from its central
/// directory. `None` when the directory cannot be read (zip64, damage).
fn zip_has_apple_double(path: &Path) -> Option<bool> {
    use std::io::{Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let tail_len = length.min(65_557);
    file.seek(SeekFrom::Start(length - tail_len)).ok()?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail).ok()?;
    let end = tail
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")?;
    let record = tail.get(end..end + 22)?;
    let u16_at = |bytes: &[u8], at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
    let u32_at = |bytes: &[u8], at: usize| {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as u64
    };
    let (count, size, offset) = (u16_at(record, 10), u32_at(record, 12), u32_at(record, 16));
    if count == 0xffff || offset == 0xffff_ffff || size > 64 << 20 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut directory = vec![0u8; size as usize];
    file.read_exact(&mut directory).ok()?;
    let mut at = 0;
    for _ in 0..count {
        let header = directory.get(at..at + 46)?;
        if &header[..4] != b"PK\x01\x02" {
            return None;
        }
        let (name_len, extra_len, comment_len) =
            (u16_at(header, 28), u16_at(header, 30), u16_at(header, 32));
        let name = directory.get(at + 46..at + 46 + name_len)?;
        let base = name
            .rsplit(|byte| *byte == b'/')
            .find(|part| !part.is_empty())
            .unwrap_or(name);
        if name.starts_with(b"__MACOSX/") || base.starts_with(b"._") {
            return Some(true);
        }
        at += 46 + name_len + extra_len + comment_len;
    }
    Some(false)
}

/// Extract one container into the existing directory `dest`.
pub fn extract(path: &Path, dest: &Path, kind: Kind, work: &Path) -> Result<()> {
    super::guard(dest)?;
    let name = display_name(path);
    match kind {
        Kind::Naked | Kind::Pkg => {
            let target = dest.join(&name);
            std::fs::copy(path, &target)
                .with_context(|| format!("copy {} to {}", path.display(), target.display()))?;
        }
        // Linux has no `ditto` and need not have `unzip` (brew installs one
        // as a dependency there), so extract natively, as tap sources do.
        Kind::Zip if !cfg!(target_os = "macos") => {
            let file =
                std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
            zip::ZipArchive::new(file)
                .and_then(|mut zip| zip.extract(dest))
                .with_context(|| {
                    format!(
                        "extract the zip archive {name}. The download may be damaged; delete it with `fm cleanup` and try again"
                    )
                })?;
        }
        Kind::Zip => {
            // AppleDouble entries (`__MACOSX/`, `._x`) carry resource forks and
            // extended attributes that only ditto restores; ditto also reads
            // archives unzip rejects.
            let use_ditto = zip_has_apple_double(path).unwrap_or(true);
            let unzipped = !use_ditto
                && Command::new("/usr/bin/unzip")
                    .args(["-qq", "-o"])
                    .arg(path)
                    .arg("-d")
                    .arg(dest)
                    .env("TZ", "UTC")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .context("start unzip")?
                    .success();
            if !unzipped {
                for child in children(dest)? {
                    crate::install::make_writable_and_remove(&child)?;
                }
                run(
                    Command::new("/usr/bin/ditto")
                        .args(["-x", "-k"])
                        .arg(path)
                        .arg(dest),
                    &format!("ditto -x -k {name}"),
                )?;
            }
        }
        // Linux need not have the xz, bzip2 or zstd programs tar runs.
        Kind::Tar if !cfg!(target_os = "macos") => crate::unpack::extract_tar(path, dest)?,
        Kind::Tar => {
            run(
                Command::new("/usr/bin/tar")
                    .args(["-x", "--no-same-owner", "-f"])
                    .arg(path)
                    .arg("-C")
                    .arg(dest)
                    .env("LC_ALL", "en_US.UTF-8"),
                &format!("tar -x {name}"),
            )?;
        }
        Kind::Gzip => {
            let stem = name
                .strip_suffix(".gz")
                .filter(|stem| !stem.is_empty())
                .unwrap_or("download");
            let target = dest.join(stem);
            let mut decoder = flate2::read::GzDecoder::new(std::fs::File::open(path)?);
            let mut out = std::fs::File::create(&target)
                .with_context(|| format!("create {}", target.display()))?;
            std::io::copy(&mut decoder, &mut out).with_context(|| format!("decompress {name}"))?;
        }
        Kind::Xar => {
            run(
                Command::new("/usr/bin/xar")
                    .arg("-x")
                    .arg("-f")
                    .arg(path)
                    .arg("-C")
                    .arg(dest),
                &format!("xar -x {name}"),
            )?;
        }
        Kind::Dmg => extract_dmg(path, dest, work)?,
        Kind::SevenZip => bail!(
            "{name} is a 7-Zip archive, which this version of ferment cannot extract yet. Update with `fm self-update` and try again"
        ),
    }
    Ok(())
}

/// Extract, and when the result is exactly one file that is itself an
/// archive, extract that too. The result lands in `dest`.
pub fn extract_nestedly(path: &Path, dest: &Path, kind: Kind, work: &Path) -> Result<()> {
    if matches!(kind, Kind::Naked | Kind::Pkg) {
        return extract(path, dest, kind, work);
    }
    let temp = tempfile::Builder::new()
        .prefix("extract")
        .tempdir_in(work)
        .with_context(|| format!("create a temporary directory in {}", work.display()))?;
    extract(path, temp.path(), kind, work)?;
    let entries = children(temp.path())?;
    if let [only] = entries.as_slice()
        && only.symlink_metadata().is_ok_and(|meta| meta.is_file())
    {
        let inner = detect(only, None)?;
        if inner != Kind::Naked {
            return extract_nestedly(only, dest, inner, work);
        }
    }
    move_children(temp.path(), dest)
}

/// Stage a download: honour `container nested:`/`type:`, then extract.
pub fn stage(
    download: &Path,
    dest: &Path,
    container: Option<&Map<String, Value>>,
    work: &Path,
) -> Result<()> {
    std::fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    let explicit = container
        .and_then(|args| args.get("type"))
        .and_then(Value::as_str);
    let kind = detect(download, explicit)?;
    match container
        .and_then(|args| args.get("nested"))
        .and_then(Value::as_str)
    {
        Some(nested) => {
            let temp = tempfile::Builder::new()
                .prefix("outer")
                .tempdir_in(work)
                .with_context(|| format!("create a temporary directory in {}", work.display()))?;
            extract(download, temp.path(), kind, work)?;
            let inner = super::inside(temp.path(), nested)?;
            if !inner.exists() {
                bail!(
                    "the nested container {nested} is not in the download. Run `fm update`; if it persists, report it to the cask's maintainers"
                );
            }
            finalize_tree(temp.path(), None)?;
            let inner_kind = detect(&inner, None)?;
            extract_nestedly(&inner, dest, inner_kind, work)
        }
        None => extract_nestedly(download, dest, kind, work),
    }
}

/// Make every file owner-writable and, when `quarantine` is given, copy the
/// download's quarantine attribute (with the no-translocation bit) to every
/// file and directory, like brew's `Quarantine.propagate`.
pub fn finalize_tree(root: &Path, quarantine: Option<&str>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let value = quarantine.map(|value| {
        let (flags, rest) = value.split_once(';').unwrap_or((value, ""));
        let flags = u32::from_str_radix(flags, 16).unwrap_or(0x0081) | 0x0100;
        format!("{flags:04x};{rest}")
    });
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o200 == 0 {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | 0o200));
        }
        if let Some(value) = &value {
            let _ = xattr::set(&path, super::fetch::QUARANTINE, value.as_bytes());
        }
        if meta.is_dir() {
            stack.extend(children(&path)?);
        }
    }
    Ok(())
}

/// Mount points from `hdiutil attach -plist` output.
fn mount_points(plist: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut rest = plist;
    while let Some(at) = rest.find("<key>mount-point</key>") {
        rest = &rest[at + 22..];
        if let Some(start) = rest.find("<string>")
            && let Some(end) = rest[start..].find("</string>")
        {
            let value = &rest[start + 8..start + end];
            let value = value
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&");
            out.push(PathBuf::from(value));
        }
    }
    out
}

fn attach(image: &Path, mount_root: &Path) -> Result<std::process::Output> {
    let mut child = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-plist", "-nobrowse", "-readonly", "-mountrandom"])
        .arg(mount_root)
        .arg(image)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start hdiutil attach")?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        // Decline a licence agreement instead of waiting for input.
        let _ = stdin.write_all(b"qn\n");
    }
    child.wait_with_output().context("wait for hdiutil attach")
}

fn detach(mount: &Path) {
    for attempt in 0..3 {
        let mut command = Command::new("/usr/bin/hdiutil");
        command.arg("detach");
        if attempt == 2 {
            command.arg("-force");
        }
        let detached = command
            .arg(mount)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if detached {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    crate::ui::warn(&format!(
        "could not detach the disk image at {}. Detach it with `hdiutil detach -force {}`",
        mount.display(),
        mount.display()
    ));
}

fn extract_dmg(image: &Path, dest: &Path, work: &Path) -> Result<()> {
    let name = display_name(image);
    let mount_root = tempfile::Builder::new()
        .prefix("homebrew-dmg")
        .tempdir_in(work)
        .with_context(|| format!("create a temporary directory in {}", work.display()))?;
    let mut output = attach(image, mount_root.path())?;
    if !output.status.success() && !output.stdout.is_empty() {
        // A licence agreement was shown and declined: convert to a plain image.
        let converted = mount_root.path().join("converted");
        run(
            Command::new("/usr/bin/hdiutil")
                .args(["convert", "-quiet", "-format", "UDTO", "-o"])
                .arg(&converted)
                .arg(image),
            &format!("hdiutil convert {name}"),
        )?;
        output = attach(&converted.with_extension("cdr"), mount_root.path())?;
    }
    if !output.status.success() {
        bail!(
            "hdiutil could not attach {name}: {}. The download may be damaged; delete it with `fm cleanup` and try again",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mounts = mount_points(&String::from_utf8_lossy(&output.stdout));
    let copied = (|| -> Result<()> {
        if mounts.is_empty() {
            bail!(
                "hdiutil attached {name} but reported no mounted volume. Try again; if it persists, report it"
            );
        }
        for mount in &mounts {
            for entry in children(mount)? {
                let Some(file_name) = entry.file_name() else {
                    continue;
                };
                if DMG_METADATA.iter().any(|skip| file_name == *skip) {
                    continue;
                }
                // Skip aliases such as `Applications -> /Applications`.
                if let Ok(link) = std::fs::read_link(&entry)
                    && link.is_absolute()
                {
                    continue;
                }
                run(
                    Command::new("/usr/bin/ditto")
                        .arg(&entry)
                        .arg(dest.join(file_name)),
                    &format!("ditto {}", entry.display()),
                )?;
            }
        }
        Ok(())
    })();
    for mount in &mounts {
        detach(mount);
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real bzip2-compressed disk image is attached read-only, copied and
    /// detached; the `Applications -> /Applications` alias is skipped.
    #[test]
    #[cfg(target_os = "macos")]
    fn bzip2_disk_image_stages() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("volume");
        std::fs::create_dir_all(source.join("Demo.app/Contents")).unwrap();
        std::fs::write(source.join("Demo.app/Contents/Info.plist"), b"<plist/>").unwrap();
        std::os::unix::fs::symlink("/Applications", source.join("Applications")).unwrap();
        let image = dir.path().join(format!("{}--Demo.dmg", "d".repeat(64)));
        let created = Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-format", "UDBZ", "-srcfolder"])
            .arg(&source)
            .arg(&image)
            .status()
            .unwrap();
        assert!(created.success());
        assert_eq!(detect(&image, None).unwrap(), Kind::Dmg);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let dest = dir.path().join("staged");
        stage(&image, &dest, None, &work).unwrap();
        assert!(dest.join("Demo.app/Contents/Info.plist").is_file());
        assert!(dest.join("Applications").symlink_metadata().is_err());
        let mounts = String::from_utf8(
            Command::new("/usr/bin/hdiutil")
                .arg("info")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            !mounts.contains(&image.to_string_lossy().into_owned()),
            "the image is still attached"
        );
    }

    #[cfg(target_os = "macos")]
    fn zip_fixture(dir: &Path, files: &[(&str, &[u8])]) -> PathBuf {
        let source = dir.join("src");
        for (name, data) in files {
            let path = source.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let archive = dir.join(format!("{}--fixture.zip", "a".repeat(64)));
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--norsrc"])
            .arg(&source)
            .arg(&archive)
            .status()
            .unwrap();
        assert!(status.success());
        archive
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn detects_by_magic_and_extension() {
        let dir = tempfile::tempdir().unwrap();
        let zip = zip_fixture(dir.path(), &[("a.txt", b"x")]);
        assert_eq!(detect(&zip, None).unwrap(), Kind::Zip);
        let font = dir.path().join("Font.ttf");
        std::fs::write(&font, [0u8, 1, 0, 0, 0, 0]).unwrap();
        assert_eq!(detect(&font, None).unwrap(), Kind::Naked);
        assert_eq!(detect(&font, Some("zip")).unwrap(), Kind::Zip);
        let mut dmg = vec![0u8; 2048];
        // A bzip2-compressed (UDBZ) image starts with bzip2 magic.
        dmg[..3].copy_from_slice(b"BZh");
        dmg[2048 - 512..2048 - 508].copy_from_slice(b"koly");
        let image = dir.path().join("x.bin");
        std::fs::write(&image, &dmg).unwrap();
        assert_eq!(detect(&image, None).unwrap(), Kind::Dmg);
        assert!(detect(&font, Some("rar")).is_err());
        assert_eq!(display_name(&zip), "fixture.zip");
        // `--norsrc` writes no AppleDouble entries; a file with extended
        // attributes archived with resources gets a `._` entry.
        assert_eq!(zip_has_apple_double(&zip), Some(false));
        let rich = dir.path().join("rich");
        std::fs::create_dir_all(&rich).unwrap();
        std::fs::write(rich.join("f"), b"x").unwrap();
        xattr::set(rich.join("f"), "com.example.test", b"1").unwrap();
        let with_rsrc = dir.path().join("rich.zip");
        assert!(
            Command::new("/usr/bin/ditto")
                .args(["-c", "-k"])
                .arg(&rich)
                .arg(&with_rsrc)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(zip_has_apple_double(&with_rsrc), Some(true));
        assert_eq!(zip_has_apple_double(&font), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn zip_with_one_nested_zip_is_extracted_twice() {
        let dir = tempfile::tempdir().unwrap();
        let inner_dir = dir.path().join("inner");
        std::fs::create_dir_all(&inner_dir).unwrap();
        let inner = zip_fixture(
            &inner_dir,
            &[("Tool.app/Contents/Info.plist", b"plist"), ("tool", b"bin")],
        );
        let outer_dir = dir.path().join("outer");
        std::fs::create_dir_all(outer_dir.join("src")).unwrap();
        std::fs::copy(&inner, outer_dir.join("src/Tool.zip")).unwrap();
        let archive = outer_dir.join("outer.zip");
        assert!(
            Command::new("/usr/bin/ditto")
                .args(["-c", "-k"])
                .arg(outer_dir.join("src"))
                .arg(&archive)
                .status()
                .unwrap()
                .success()
        );
        let dest = dir.path().join("staged");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        stage(&archive, &dest, None, &work).unwrap();
        assert!(dest.join("Tool.app/Contents/Info.plist").is_file());
        assert!(dest.join("tool").is_file());
    }

    #[test]
    fn naked_files_keep_their_name_and_tar_extracts() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let font = dir.path().join(format!("{}--FiraCode.ttf", "b".repeat(64)));
        std::fs::write(&font, [0u8, 1, 0, 0]).unwrap();
        let dest = dir.path().join("staged");
        stage(&font, &dest, None, &work).unwrap();
        assert!(dest.join("FiraCode.ttf").is_file());

        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "pkg/bin/tool", &b"abc"[..])
            .unwrap();
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        let archive = dir.path().join("tool.tar.gz");
        std::fs::write(&archive, bytes).unwrap();
        assert_eq!(detect(&archive, None).unwrap(), Kind::Tar);
        let dest = dir.path().join("staged2");
        stage(&archive, &dest, None, &work).unwrap();
        assert_eq!(std::fs::read(dest.join("pkg/bin/tool")).unwrap(), b"abc");
    }

    /// A zip stages on every platform (unzip on macOS, natively elsewhere)
    /// and keeps the executable bit and symlinks a cask binary needs.
    #[test]
    fn zip_keeps_modes_and_symlinks() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join(format!("{}--tool.zip", "c".repeat(64)));
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o755);
        writer.start_file("bin/tool", options).unwrap();
        writer.write_all(b"#!/bin/sh\n").unwrap();
        writer.add_symlink("tool", "bin/tool", options).unwrap();
        writer.finish().unwrap();
        assert_eq!(detect(&archive, None).unwrap(), Kind::Zip);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let dest = dir.path().join("staged");
        stage(&archive, &dest, None, &work).unwrap();
        let mode = std::fs::metadata(dest.join("bin/tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the executable bit was lost");
        assert_eq!(
            std::fs::read_link(dest.join("tool")).unwrap(),
            Path::new("bin/tool")
        );
    }

    #[test]
    fn plist_mount_points() {
        let plist = "<dict><key>mount-point</key>\n<string>/private/tmp/dmg.X/Foo &amp; Bar</string></dict><key>mount-point</key><string>/b</string>";
        assert_eq!(
            mount_points(plist),
            [
                PathBuf::from("/private/tmp/dmg.X/Foo & Bar"),
                PathBuf::from("/b")
            ]
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn quarantine_propagates_with_no_translocation_bit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        finalize_tree(dir.path(), Some("0081;6b1db2c8;Homebrew Cask;ABC")).unwrap();
        let value = xattr::get(&file, super::super::fetch::QUARANTINE)
            .unwrap()
            .unwrap();
        assert_eq!(
            String::from_utf8(value).unwrap(),
            "0181;6b1db2c8;Homebrew Cask;ABC"
        );
    }
}
