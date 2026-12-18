//! `install-info` and `install-info --delete`, done natively: the tool comes
//! with texinfo, which neither macOS nor most Linux systems install.
//!
//! An info page names its menu sections with `INFO-DIR-SECTION <name>` and
//! its menu entries between `START-INFO-DIR-ENTRY` and `END-INFO-DIR-ENTRY`.
//! The `dir` file is a header up to `* Menu:`, then section titles (lines in
//! column 0) each followed by entries (`* ` lines and their indented
//! continuation lines), kept in alphabetical order like texinfo does.

use anyhow::{Context as _, Result};
use std::io::Read as _;
use std::path::Path;

const HEADER: &str = "This is the file .../info/dir, which contains the\n\
topmost node of the Info hierarchy, called (dir)Top.\n\
The first time you invoke Info you start off looking at this node.\n\
\x1f\n\
File: dir,\tNode: Top\tThis is the top of the INFO tree\n\
\n\
  This (the Directory node) gives a menu of major topics.\n\
  Typing \"q\" exits, \"H\" lists all Info commands, \"d\" returns here,\n\
  \"h\" gives a primer for first-timers,\n\
  \"mEmacs<Return>\" visits the Emacs manual, etc.\n\
\n\
  In Emacs, you can click mouse button 2 on a menu item or cross reference\n\
  to select it.\n\
\n\
* Menu:\n";

struct Section {
    title: String,
    entries: Vec<String>,
}

struct Dir {
    header: String,
    /// Entries before the first section title keep an empty title.
    sections: Vec<Section>,
}

impl Dir {
    /// A missing file starts from the standard header; a file that cannot
    /// be read is an error, so it is never replaced by an empty one.
    fn read(path: &Path) -> Result<Dir> {
        let text = match std::fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        };
        let Some(menu) = text.find("\n* Menu:") else {
            return Ok(Dir {
                header: HEADER.to_owned(),
                sections: Vec::new(),
            });
        };
        let body_at = text[menu + 1..]
            .find('\n')
            .map_or(text.len(), |end| menu + 1 + end + 1);
        let mut sections = vec![Section {
            title: String::new(),
            entries: Vec::new(),
        }];
        for line in text[body_at..].lines() {
            let current = sections.last_mut().expect("one section");
            if line.trim().is_empty() {
                continue;
            } else if line.starts_with("* ") {
                current.entries.push(format!("{line}\n"));
            } else if line.starts_with([' ', '\t']) {
                match current.entries.last_mut() {
                    Some(entry) => entry.push_str(&format!("{line}\n")),
                    None => current.entries.push(format!("{line}\n")),
                }
            } else {
                sections.push(Section {
                    title: line.to_owned(),
                    entries: Vec::new(),
                });
            }
        }
        Ok(Dir {
            header: text[..body_at].to_owned(),
            sections,
        })
    }

    fn write(&self, path: &Path) -> Result<()> {
        let mut text = self.header.clone();
        for section in &self.sections {
            if section.title.is_empty() && section.entries.is_empty() {
                continue;
            }
            if !section.title.is_empty() {
                text.push('\n');
                text.push_str(&section.title);
                text.push('\n');
            }
            for entry in &section.entries {
                text.push_str(entry);
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        crate::store::write_atomic(path, text.as_bytes())
    }

    /// Remove every entry that points at the info file `name`; drop the
    /// sections that become empty.
    fn remove(&mut self, name: &str) {
        let target = format!("({name})");
        let target_info = format!("({name}.info)");
        for section in &mut self.sections {
            let before = section.entries.len();
            section
                .entries
                .retain(|entry| !entry.contains(&target) && !entry.contains(&target_info));
            if before > 0 && section.entries.is_empty() {
                section.title.clear();
            }
        }
        self.sections
            .retain(|section| !section.title.is_empty() || !section.entries.is_empty());
    }
}

/// The info file's name as menu entries cite it: `wget` for `wget.info.gz`.
fn info_name(page: &Path) -> String {
    let base = page
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = base.strip_suffix(".gz").unwrap_or(&base);
    base.strip_suffix(".info").unwrap_or(base).to_owned()
}

/// The page's `INFO-DIR-SECTION`s and its menu entries.
fn dir_entries(page: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut bytes = Vec::new();
    let file = std::fs::File::open(page).with_context(|| format!("open {}", page.display()))?;
    if page.extension().is_some_and(|ext| ext == "gz") {
        flate2::read::GzDecoder::new(file).read_to_end(&mut bytes)
    } else {
        std::io::BufReader::new(file).read_to_end(&mut bytes)
    }
    .with_context(|| format!("read {}", page.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut sections = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if let Some(section) = line.strip_prefix("INFO-DIR-SECTION ") {
            sections.push(section.trim().to_owned());
        } else if line.starts_with("START-INFO-DIR-ENTRY") {
            inside = true;
        } else if line.starts_with("END-INFO-DIR-ENTRY") {
            inside = false;
        } else if inside && line.starts_with("* ") {
            entries.push(format!("{line}\n"));
        } else if inside
            && !line.trim().is_empty()
            && let Some(entry) = entries.last_mut()
        {
            entry.push_str(&format!("{line}\n"));
        }
    }
    if sections.is_empty() {
        sections.push("Miscellaneous".to_owned());
    }
    Ok((sections, entries))
}

/// `install-info --quiet <page> <dir_file>`. A page without menu entries
/// changes nothing, like texinfo's tool, which only warns.
pub fn install(page: &Path, dir_file: &Path) -> Result<()> {
    let (sections, entries) = dir_entries(page)?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut dir = Dir::read(dir_file)?;
    dir.remove(&info_name(page));
    for title in sections {
        let index = match dir
            .sections
            .iter()
            .position(|section| section.title == title)
        {
            Some(index) => index,
            None => {
                dir.sections.push(Section {
                    title,
                    entries: Vec::new(),
                });
                dir.sections.len() - 1
            }
        };
        let section = &mut dir.sections[index];
        for entry in &entries {
            let key = entry.to_lowercase();
            let at = section
                .entries
                .iter()
                .position(|existing| existing.to_lowercase() > key)
                .unwrap_or(section.entries.len());
            section.entries.insert(at, entry.clone());
        }
    }
    dir.write(dir_file)
}

/// `install-info --delete --quiet <page> <dir_file>`.
pub fn uninstall(page: &Path, dir_file: &Path) -> Result<()> {
    if !dir_file.exists() {
        return Ok(());
    }
    let mut dir = Dir::read(dir_file)?;
    dir.remove(&info_name(page));
    dir.write(dir_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(dir: &Path, name: &str, section: &str, entry: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{name}.info"));
        std::fs::write(
            &path,
            format!(
                "This is {name}.info.\n\nINFO-DIR-SECTION {section}\nSTART-INFO-DIR-ENTRY\n{entry}\nEND-INFO-DIR-ENTRY\n\n\x1f\nFile: {name}.info\n"
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn adds_sorted_entries_and_removes_them_with_empty_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_file = tmp.path().join("dir");
        let wget = page(
            tmp.path(),
            "wget",
            "Network applications",
            "* Wget: (wget).         Non-interactive network downloader.",
        );
        let curl = page(
            tmp.path(),
            "curlish",
            "Network applications",
            "* Curlish: (curlish).   Transfers data.\n    Second line.",
        );
        let sed = page(
            tmp.path(),
            "sed",
            "Text creation",
            "* sed: (sed).  Stream EDitor.",
        );
        install(&wget, &dir_file).unwrap();
        install(&curl, &dir_file).unwrap();
        install(&sed, &dir_file).unwrap();
        // Installing twice does not duplicate the entry.
        install(&wget, &dir_file).unwrap();
        let text = std::fs::read_to_string(&dir_file).unwrap();
        assert!(text.starts_with("This is the file .../info/dir"), "{text}");
        let body = &text[text.find("* Menu:\n").unwrap() + 8..];
        assert_eq!(
            body,
            "\nNetwork applications\n\
             * Curlish: (curlish).   Transfers data.\n    Second line.\n\
             * Wget: (wget).         Non-interactive network downloader.\n\
             \nText creation\n\
             * sed: (sed).  Stream EDitor.\n"
        );
        uninstall(&sed, &dir_file).unwrap();
        uninstall(&curl, &dir_file).unwrap();
        let body = std::fs::read_to_string(&dir_file).unwrap();
        let body = &body[body.find("* Menu:\n").unwrap() + 8..];
        assert_eq!(
            body,
            "\nNetwork applications\n* Wget: (wget).         Non-interactive network downloader.\n"
        );
    }

    #[test]
    fn reads_gzipped_pages() {
        use std::io::Write as _;
        let tmp = tempfile::tempdir().unwrap();
        let plain = page(tmp.path(), "gmp", "GNU libraries", "* gmp: (gmp).  GNU MP.");
        let gz = tmp.path().join("gmp.info.gz");
        let mut encoder =
            flate2::write::GzEncoder::new(std::fs::File::create(&gz).unwrap(), Default::default());
        encoder.write_all(&std::fs::read(&plain).unwrap()).unwrap();
        encoder.finish().unwrap();
        let dir_file = tmp.path().join("dir");
        install(&gz, &dir_file).unwrap();
        assert!(
            std::fs::read_to_string(&dir_file)
                .unwrap()
                .contains("\nGNU libraries\n* gmp: (gmp).  GNU MP.\n")
        );
    }
}
