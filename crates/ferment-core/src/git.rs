//! The git operations taps need, done with gitoxide: macOS has `git` only
//! with the Command Line Tools, and minimal Linux systems have none. Taps
//! stay ordinary git repositories, so brew and `git` keep working on them.

use anyhow::{Context as _, Result, bail};
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Ctrl-C stops fm at once (see [`crate::interrupt`]), so gitoxide's own
/// interrupt flag is never raised.
static NEVER: AtomicBool = AtomicBool::new(false);

/// gitoxide's defaults with the git installation's configuration (for
/// credential helpers), but never a terminal prompt for a user name or
/// password: a missing or private repository fails at once, as git did with
/// `GIT_TERMINAL_PROMPT=0`.
fn open_options() -> gix::open::Options {
    let mut options = gix::open::Options::default_for_level(gix::sec::Trust::Full)
        .config_overrides(["gitoxide.credentials.terminalPrompt=false"]);
    options.permissions.config.git_binary = true;
    options
}

/// Hand the HTTPS client the extra CA bundles fm's own client trusts
/// ([`crate::http::extra_certificates`]); the OS trust store is the default.
fn configure_transport(
    connection: &mut gix::remote::Connection<
        '_,
        '_,
        '_,
        Box<dyn gix::protocol::transport::client::blocking_io::Transport + Send>,
    >,
    repo: &gix::Repository,
    url: &gix::Url,
) -> Result<()> {
    use gix::protocol::transport::client::blocking_io::http;
    let certificates = crate::http::extra_certificates();
    if certificates.is_empty() {
        return Ok(());
    }
    let Some(options) = repo
        .transport_options(
            gix::bstr::BStr::new(&url.to_bstring()),
            Some(gix::bstr::BStr::new("origin")),
        )
        .context("read the HTTP settings from the git configuration")?
    else {
        return Ok(());
    };
    let mut options = options.downcast::<http::Options>().map_err(|_| {
        anyhow::anyhow!(
            "the git HTTP settings have an unexpected type, so the extra CA bundles cannot be used. Report this to ferment"
        )
    })?;
    let reqwest_options = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            Ok(builder.tls_certs_merge(certificates.clone()))
        })),
        configure_request: None,
    };
    options.backend = Some(std::sync::Arc::new(std::sync::Mutex::new(reqwest_options)));
    connection.set_transport_options(options);
    Ok(())
}

/// `git clone --origin=origin <url> <dir>`.
pub fn clone(url: &str, dir: &Path) -> Result<()> {
    let mut prepare = gix::clone::PrepareFetch::new(
        url,
        dir,
        gix::create::Kind::WithWorktree,
        Default::default(),
        open_options(),
    )
    .with_context(|| format!("start a clone of {url} into {}", dir.display()))?
    .configure_connection(|connection| {
        let repo = connection.remote().repo().clone();
        let url = connection
            .remote()
            .url(gix::remote::Direction::Fetch)
            .cloned();
        if let Some(url) = url {
            configure_transport(connection, &repo, &url).map_err(|error| {
                gix::Error::from_error(std::io::Error::other(format!("{error:#}")))
            })?;
        }
        Ok(())
    });
    let (mut checkout, _) = prepare
        .fetch_then_checkout(gix::progress::Discard, &NEVER)
        .with_context(|| format!("download {url}"))?;
    checkout
        .main_worktree(gix::progress::Discard, &NEVER)
        .with_context(|| format!("check out the files of {url}"))?;
    // brew clones taps with `--config core.fsmonitor=false`.
    config_set(dir, "core.fsmonitor", "false")
}

/// `git rev-parse HEAD`.
pub fn head(dir: &Path) -> Option<String> {
    Some(gix::open(dir).ok()?.head_id().ok()?.to_string())
}

/// `git pull --ff-only`: fetch the branch's remote, then move the branch,
/// the index and the files to the fetched commit. Fails without changing
/// anything when the branch has diverged or when a file the update changes
/// has local changes; local changes to other files are kept. Returns
/// whether the branch moved.
pub fn pull_ff_only(dir: &Path) -> Result<bool> {
    use gix::object::tree::diff::ChangeDetached as Change;
    let mut repo = gix::open_opts(dir, open_options())
        .with_context(|| format!("open the git repository {}", dir.display()))?;
    // Reflog entries need a committer. Without a git identity (common when
    // git is not installed) use gitoxide's generic one, as its clone does.
    repo.committer_or_set_generic_fallback()
        .context("read the committer identity from the git configuration")?;
    let repo = repo;
    let branch = repo.head_name()?.with_context(|| {
        format!(
            "{} is not on a branch, so it cannot be updated. Run `fm untap` and `fm tap` for this tap to clone it again",
            dir.display()
        )
    })?;
    let direction = gix::remote::Direction::Fetch;
    let remote = repo
        .branch_remote(branch.as_ref().shorten(), direction)
        .with_context(|| {
            format!(
                "the branch {} of {} has no remote to pull from",
                branch.as_ref().shorten(),
                dir.display()
            )
        })??;
    let url = remote.url(direction).cloned();
    let mut connection = remote.connect(direction).context("connect to the remote")?;
    if let Some(url) = url {
        configure_transport(&mut connection, &repo, &url)?;
    }
    connection
        .prepare_fetch(gix::progress::Discard, Default::default())
        .context("start the fetch")?
        .receive(gix::progress::Discard, &NEVER)
        .context("fetch from the remote")?;
    let tracking = repo
        .branch_remote_tracking_ref_name(branch.as_ref(), direction)
        .with_context(|| {
            format!(
                "the branch {} has no remote-tracking branch",
                branch.as_ref().shorten()
            )
        })??;
    let new = repo.find_reference(tracking.as_ref())?.peel_to_commit()?.id;
    let old = repo.head_id()?.detach();
    if new == old {
        return Ok(false);
    }
    if repo.merge_base(old, new)?.map(|id| id.detach()) != Some(old) {
        bail!(
            "{} has commits that are not on its remote, so it cannot be fast-forwarded. Run `fm untap` and `fm tap` for this tap to clone it again",
            dir.display()
        );
    }
    let old_tree = repo.find_commit(old)?.tree()?;
    let new_tree = repo.find_commit(new)?.tree()?;
    let mut options = gix::diff::Options::default();
    options.track_path().track_rewrites(None);
    let changes = repo.diff_tree_to_tree(&old_tree, &new_tree, options)?;
    let workdir = repo
        .workdir()
        .with_context(|| format!("{} has no working tree", dir.display()))?
        .to_owned();
    let is_file = |mode: &gix::objs::tree::EntryMode| !mode.is_tree() && !mode.is_commit();
    // Like git, refuse when a file the update changes has local changes.
    for change in &changes {
        let (location, previous) = match change {
            Change::Addition {
                location,
                entry_mode,
                ..
            } if is_file(entry_mode) => (location, None),
            Change::Deletion {
                location,
                entry_mode,
                id,
                ..
            } if is_file(entry_mode) => (location, Some(*id)),
            Change::Modification {
                location,
                previous_entry_mode,
                previous_id,
                ..
            } if is_file(previous_entry_mode) => (location, Some(*previous_id)),
            _ => continue,
        };
        let path = workdir.join(OsStr::from_bytes(location));
        let current = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) => {
                let bytes = if meta.file_type().is_symlink() {
                    std::fs::read_link(&path)?.into_os_string().into_vec()
                } else {
                    std::fs::read(&path).with_context(|| format!("read {}", path.display()))?
                };
                Some(gix::objs::compute_hash(
                    repo.object_hash(),
                    gix::object::Kind::Blob,
                    &bytes,
                )?)
            }
            Err(_) => None,
        };
        if current != previous {
            bail!(
                "your local changes to {} would be overwritten by the update. Move your changes out of the tap, or run `fm untap` and `fm tap` for this tap to clone it again",
                path.display()
            );
        }
    }
    // Files, index and branch change together: a signal waits until all
    // three are written, so a tap is never left half-updated.
    let _deferred = crate::interrupt::defer();
    for change in &changes {
        match change {
            Change::Deletion {
                location,
                entry_mode,
                ..
            } if is_file(entry_mode) => {
                let path = workdir.join(OsStr::from_bytes(location));
                std::fs::remove_file(&path)
                    .with_context(|| format!("remove {}", path.display()))?;
                for parent in path.ancestors().skip(1) {
                    if parent == workdir || std::fs::remove_dir(parent).is_err() {
                        break;
                    }
                }
            }
            Change::Addition {
                location,
                entry_mode,
                id,
                ..
            }
            | Change::Modification {
                location,
                entry_mode,
                id,
                ..
            } if is_file(entry_mode) => {
                let path = workdir.join(OsStr::from_bytes(location));
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                }
                let data = repo.find_object(*id)?.detach().data;
                if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_dir()) {
                    std::fs::remove_file(&path)
                        .with_context(|| format!("replace {}", path.display()))?;
                }
                if entry_mode.is_link() {
                    std::os::unix::fs::symlink(OsStr::from_bytes(&data), &path)
                        .with_context(|| format!("create the symlink {}", path.display()))?;
                } else {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::write(&path, &data)
                        .with_context(|| format!("write {}", path.display()))?;
                    let mode = if entry_mode.is_executable() {
                        0o755
                    } else {
                        0o644
                    };
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
                }
            }
            _ => {}
        }
    }
    // The new index keeps the file status of unchanged entries and reads
    // that of changed ones from disk, so `git status` stays fast and clean.
    let old_index = repo.open_index().context("read the git index")?;
    let mut index = repo.index_from_tree(&new_tree.id)?;
    let changed: std::collections::HashSet<&gix::bstr::BStr> =
        changes.iter().map(|change| change.location()).collect();
    let (entries, path_backing) = index.entries_mut_and_pathbacking();
    for entry in entries.iter_mut() {
        let location = entry.path_in(path_backing);
        let kept = (!changed.contains(location))
            .then(|| old_index.entry_by_path(location))
            .flatten()
            .filter(|old| old.id == entry.id);
        entry.stat = match kept {
            Some(old) => old.stat,
            None => {
                let path = workdir.join(OsStr::from_bytes(location));
                let meta = gix::index::fs::Metadata::from_path_no_follow(&path)
                    .with_context(|| format!("read the status of {}", path.display()))?;
                gix::index::entry::Stat::from_fs(&meta)?
            }
        };
    }
    index
        .write(Default::default(), Default::default())
        .context("write the git index")?;
    repo.reference(
        branch.as_ref(),
        new,
        gix::refs::transaction::PreviousValue::MustExistAndMatch(old.into()),
        "pull --ff-only: Fast-forward",
    )
    .context("move the branch")?;
    Ok(true)
}

/// `git config --get <key>` in the repository at `dir`.
pub fn config_get(dir: &Path, key: &str) -> Option<String> {
    let file = gix::config::File::from_path_no_includes(
        dir.join(".git/config"),
        gix::config::Source::Local,
    )
    .ok()?;
    Some(file.string(key)?.to_string())
}

/// `git config --replace-all <key> <value>` in the repository at `dir`.
pub fn config_set(dir: &Path, key: &str, value: &str) -> Result<()> {
    let path = dir.join(".git/config");
    let mut file =
        gix::config::File::from_path_no_includes(path.clone(), gix::config::Source::Local)
            .with_context(|| format!("read {}", path.display()))?;
    file.set_raw_value(key, value)
        .with_context(|| format!("set {key} in {}", path.display()))?;
    let mut text = Vec::new();
    file.write_to(&mut text)?;
    crate::store::write_atomic(&path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Fixtures are made with the `git` program; the code under test never runs it.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn clones_and_fast_forwards_like_git() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir_all(origin.join("sub")).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("a.txt"), "1\n").unwrap();
        std::fs::write(origin.join("b.txt"), "b\n").unwrap();
        std::fs::write(origin.join("sub/c.txt"), "c\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "one"]);

        let tap = tmp.path().join("tap");
        clone(origin.to_str().unwrap(), &tap).unwrap();
        assert_eq!(
            head(&tap).unwrap(),
            git(&origin, &["rev-parse", "HEAD"]).trim()
        );
        assert_eq!(config_get(&tap, "core.fsmonitor").as_deref(), Some("false"));
        config_set(&tap, "homebrew.devcmdrun", "true").unwrap();
        assert_eq!(
            config_get(&tap, "homebrew.devcmdrun").as_deref(),
            Some("true")
        );
        assert!(!pull_ff_only(&tap).unwrap());

        std::fs::write(origin.join("a.txt"), "2\n").unwrap();
        std::fs::remove_file(origin.join("sub/c.txt")).unwrap();
        std::fs::write(origin.join("d.sh"), "#!/bin/sh\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["update-index", "--chmod=+x", "d.sh"]);
        git(&origin, &["commit", "-q", "-m", "two"]);
        // A local change to a file the update does not touch is kept.
        std::fs::write(tap.join("b.txt"), "mine\n").unwrap();
        assert!(pull_ff_only(&tap).unwrap());
        assert_eq!(
            head(&tap).unwrap(),
            git(&origin, &["rev-parse", "HEAD"]).trim()
        );
        assert_eq!(std::fs::read_to_string(tap.join("a.txt")).unwrap(), "2\n");
        assert!(!tap.join("sub").exists());
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(tap.join("d.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        assert_eq!(git(&tap, &["status", "--porcelain"]), " M b.txt\n");
        // The index carries file status, so even plumbing sees no other change.
        assert_eq!(git(&tap, &["diff-files", "--name-only"]), "b.txt\n");
        git(&tap, &["fsck", "--no-progress"]);

        // A local change to a file the update changes stops it, untouched.
        std::fs::write(tap.join("a.txt"), "local\n").unwrap();
        std::fs::write(origin.join("a.txt"), "3\n").unwrap();
        git(&origin, &["commit", "-q", "-am", "three"]);
        let before = head(&tap).unwrap();
        let error = pull_ff_only(&tap).unwrap_err();
        assert!(
            format!("{error:#}").contains("would be overwritten"),
            "{error:#}"
        );
        assert_eq!(head(&tap).unwrap(), before);
        assert_eq!(
            std::fs::read_to_string(tap.join("a.txt")).unwrap(),
            "local\n"
        );
    }
}
