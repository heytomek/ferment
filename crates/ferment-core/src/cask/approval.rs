//! Carry an existing launch approval across an upgrade of the same signed
//! app. Any uncertainty leaves the new download's quarantine unchanged.

use super::{artifacts::Env, fetch::QUARANTINE, record::Artifact};
use std::fs::File;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use xattr::FileExt as _;

const USER_APPROVED: u16 = 0x0040;

fn bundle(path: &Path) -> Option<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()
}

fn quarantine(file: &File) -> Option<(u16, String)> {
    let value = String::from_utf8(file.get_xattr(QUARANTINE).ok()??).ok()?;
    parse_quarantine(&value)
}

fn parse_quarantine(value: &str) -> Option<(u16, String)> {
    let (flags, rest) = value.split_once(';')?;
    let mut fields = rest.split(';');
    let timestamp = fields.next()?;
    if flags.len() != 4
        || !flags.bytes().all(|b| b.is_ascii_hexdigit())
        || timestamp.is_empty()
        || !timestamp.bytes().all(|b| b.is_ascii_hexdigit())
        || fields.next()?.is_empty()
        || fields.next()?.is_empty()
        || fields.next().is_some()
    {
        return None;
    }
    Some((u16::from_str_radix(flags, 16).ok()?, rest.to_owned()))
}

// Verify the seal and require Developer ID distribution. Compare the signed
// identifier, team and designated requirement, never a display name.
#[derive(Clone, PartialEq, Eq)]
struct Identity {
    identifier: String,
    team: String,
    requirement: String,
}

fn parse_identity(description: &str, requirements: &str) -> Option<Identity> {
    let field = |key: &str| {
        let mut matches = description
            .lines()
            .filter_map(|line| line.strip_prefix(key));
        let value = matches.next()?;
        (!value.is_empty() && matches.next().is_none()).then_some(value)
    };
    let identifier = field("Identifier=")?;
    let team = field("TeamIdentifier=")?;
    let requirement = requirements.trim().strip_prefix("designated => ")?;
    if !identifier
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        || team.len() != 10
        || !team.bytes().all(|b| b.is_ascii_alphanumeric())
        || requirement.is_empty()
        || requirement.lines().count() != 1
    {
        return None;
    }
    Some(Identity {
        identifier: identifier.to_owned(),
        team: team.to_owned(),
        requirement: requirement.to_owned(),
    })
}

fn identity(path: &Path, file: &File) -> Option<Identity> {
    let details = Command::new("/usr/bin/codesign")
        .args(["--display", "--verbose=2", "-r-"])
        .arg(path)
        .output()
        .ok()?;
    if !details.status.success() {
        return None;
    }
    let signer = parse_identity(
        std::str::from_utf8(&details.stderr).ok()?,
        std::str::from_utf8(&details.stdout).ok()?,
    )?;
    let policy = format!(
        r#"-R=anchor apple generic and identifier "{}" and certificate leaf[subject.OU] = "{}" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"#,
        signer.identifier, signer.team
    );
    let checked = Command::new("/usr/bin/codesign")
        .args([
            "--verify",
            "--deep",
            "--strict",
            "--all-architectures",
            &policy,
        ])
        .arg(path)
        .output()
        .ok()?;
    // codesign operates on a path. Reject a bundle replaced during the check.
    let opened = file.metadata().ok()?;
    let current = path.symlink_metadata().ok()?;
    if !checked.status.success() || opened.dev() != current.dev() || opened.ino() != current.ino() {
        return None;
    }
    Some(signer)
}

pub(super) struct Approvals(Vec<(PathBuf, Identity)>);

fn approved(path: &Path, verify: impl Fn(&Path, &File) -> Option<Identity>) -> Option<Identity> {
    let file = bundle(path)?;
    let (flags, _) = quarantine(&file)?;
    if flags & USER_APPROVED == 0 {
        return None;
    }
    verify(path, &file)
}

impl Approvals {
    pub(super) fn capture(env: &Env<'_>, artifacts: &[Artifact]) -> Option<Self> {
        let mut entries = Vec::new();
        for artifact in artifacts.iter().filter(|a| a.key == "app") {
            let path = env.moved_target(artifact).ok()?;
            let signer = approved(&path, identity)?;
            entries.push((path, signer));
        }
        (!entries.is_empty()).then_some(Self(entries))
    }

    pub(super) fn inherit(self, apps: &[PathBuf]) {
        if let Err(error) = self.apply(apps, identity) {
            crate::ui::warn(&format!(
                "Could not preserve launch approval: {error}. macOS may prompt at next launch."
            ));
        }
    }

    fn apply(
        self,
        apps: &[PathBuf],
        verify: impl Fn(&Path, &File) -> Option<Identity>,
    ) -> anyhow::Result<()> {
        // Check the entire app set before changing any metadata. Hold the
        // directory descriptors so a later rename cannot redirect a write.
        anyhow::ensure!(apps.len() == self.0.len(), "the installed apps changed");
        let mut updates = Vec::new();
        for ((old, signer), app) in self.0.into_iter().zip(apps) {
            anyhow::ensure!(old == *app, "the app target changed");
            super::guard(app)?;
            let file = bundle(app).ok_or_else(|| anyhow::anyhow!("unavailable app bundle"))?;
            let state =
                quarantine(&file).ok_or_else(|| anyhow::anyhow!("unknown quarantine state"))?;
            anyhow::ensure!(
                verify(app, &file).as_ref() == Some(&signer),
                "the signing identity changed or could not be verified"
            );
            if state.0 & USER_APPROVED == 0 {
                updates.push((file, state));
            }
        }
        // Do not overwrite changes made while codesign was running.
        // Only the bundle root inherits approval, never nested helpers.
        for (file, state) in updates {
            anyhow::ensure!(
                quarantine(&file).as_ref() == Some(&state),
                "quarantine changed during verification"
            );
            let (flags, rest) = state;
            let value = format!("{:04x};{rest}", flags | USER_APPROVED);
            file.set_xattr(QUARANTINE, value.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_unambiguous_codesign_output() {
        let valid = "Identifier=org.example.App\nTeamIdentifier=ABCDE12345\n";
        let requirement = "designated => anchor apple generic\n";
        let signer = parse_identity(valid, requirement).unwrap();
        assert_eq!(signer.identifier, "org.example.App");
        assert_eq!(signer.team, "ABCDE12345");
        assert_eq!(signer.requirement, "anchor apple generic");
        for description in [
            "Identifier=org.example.App",
            "TeamIdentifier=ABCDE12345",
            "Identifier=invalid\"id\nTeamIdentifier=ABCDE12345",
            "Identifier=org.example.App\nTeamIdentifier=not set",
            &format!("{valid}Identifier=other"),
            &format!("{valid}TeamIdentifier=ABCDE12345"),
        ] {
            assert!(parse_identity(description, requirement).is_none());
        }
        for text in ["", "designated => ", "designated => one\ndesignated => two"] {
            assert!(parse_identity(valid, text).is_none());
        }
    }

    #[test]
    fn quarantine_requires_a_recognized_record() {
        for value in [
            "",
            "0040",
            "+040;00;Agent;id",
            "0040;xyz;Agent;id",
            "0040;;;id",
            "0040;00;Agent;",
            "0040;00;Agent;id;extra",
        ] {
            assert!(parse_quarantine(value).is_none(), "{value}");
        }
        let value = super::super::fetch::quarantine_value("01c1");
        assert_eq!(parse_quarantine(&value).unwrap().0, 0x01c1);
    }

    #[cfg(target_os = "macos")]
    mod bundles {
        use super::*;

        const NEW: &[u8] = b"0181;abcdef00;Example;new";

        fn signer() -> Identity {
            Identity {
                identifier: "org.example.App".into(),
                team: "ABCDE12345".into(),
                requirement: "example requirement".into(),
            }
        }

        #[test]
        fn only_explicit_approval_follows_the_same_app() {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("Example.app");
            let helper = app.join("Helper");
            std::fs::create_dir_all(&helper).unwrap();
            assert!(approved(&app, |_, _| panic!()).is_none());
            xattr::set(&app, QUARANTINE, NEW).unwrap();
            assert!(approved(&app, |_, _| panic!()).is_none());
            xattr::set(&app, QUARANTINE, b"00c1;12345678;Example;old").unwrap();
            assert!(approved(&app, |_, _| None).is_none());
            let old = approved(&app, |_, _| Some(signer())).unwrap();
            xattr::set(&app, QUARANTINE, NEW).unwrap();
            xattr::set(&helper, QUARANTINE, NEW).unwrap();

            let previous = Approvals(vec![(app.clone(), old)]);
            previous
                .apply(std::slice::from_ref(&app), |_, _| Some(signer()))
                .unwrap();
            assert_eq!(
                xattr::get(&app, QUARANTINE).unwrap().unwrap(),
                b"01c1;abcdef00;Example;new"
            );
            assert_eq!(xattr::get(&helper, QUARANTINE).unwrap().unwrap(), NEW);
        }

        #[test]
        fn preserve_changes_during_verification() {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().to_owned();
            xattr::set(&app, QUARANTINE, NEW).unwrap();
            let previous = Approvals(vec![(app.clone(), signer())]);
            let changed = b"0181;abcdef01;Example;changed";
            let result = previous.apply(std::slice::from_ref(&app), |_, file| {
                file.set_xattr(QUARANTINE, changed).unwrap();
                Some(signer())
            });
            assert!(result.is_err());
            assert_eq!(xattr::get(&app, QUARANTINE).unwrap().unwrap(), changed);
        }

        #[test]
        fn verify_every_target_before_inheriting_approval() {
            let dir = tempfile::tempdir().unwrap();
            let apps = [dir.path().join("First.app"), dir.path().join("Second.app")];
            for app in &apps {
                std::fs::create_dir(app).unwrap();
                xattr::set(app, QUARANTINE, NEW).unwrap();
            }
            let previous = || Approvals(apps.iter().map(|path| (path.clone(), signer())).collect());
            assert!(previous().apply(&apps[..1], |_, _| panic!()).is_err());
            assert!(
                previous()
                    .apply(&[apps[1].clone(), apps[0].clone()], |_, _| panic!())
                    .is_err()
            );
            for replacement in [
                None,
                Some(Identity {
                    identifier: "org.example.Other".into(),
                    ..signer()
                }),
                Some(Identity {
                    team: "OTHER12345".into(),
                    ..signer()
                }),
                Some(Identity {
                    requirement: "other requirement".into(),
                    ..signer()
                }),
            ] {
                let result = previous().apply(&apps, |path, _| {
                    if path == apps[0] {
                        Some(signer())
                    } else {
                        replacement.clone()
                    }
                });
                assert!(result.is_err());
                for app in &apps {
                    assert_eq!(xattr::get(app, QUARANTINE).unwrap().unwrap(), NEW);
                }
            }
            std::fs::remove_dir(&apps[1]).unwrap();
            std::os::unix::fs::symlink(&apps[0], &apps[1]).unwrap();
            assert!(previous().apply(&apps, |_, _| Some(signer())).is_err());
            assert_eq!(xattr::get(&apps[0], QUARANTINE).unwrap().unwrap(), NEW);
        }
    }
}
