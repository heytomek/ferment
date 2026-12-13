//! Placeholder replacement in text files.

use std::fs;
use std::io;
use std::path::Path;

use crate::Replacements;

/// Replaces every placeholder pair in the text file at `path`.
///
/// The file is rewritten atomically (temporary file in the same directory, same permissions,
/// rename) and only when something changed; the return value says whether it did. The rename
/// gives the file a new inode, so other hard links to it keep the old content
/// ([`crate::relocate_keg`] re-links them).
pub fn relocate_text_file(path: &Path, repl: &Replacements) -> io::Result<bool> {
    let data = fs::read(path)?;
    let Some(new) = repl.apply(&data) else {
        return Ok(false);
    };
    crate::atomic_write(path, &new)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
