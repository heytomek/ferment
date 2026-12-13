//! Brewfile evaluation.

mod common;

use common::{linux_x86, mac_arm};
use ferment_rb::{BrewfileEntry, ErrorKind, load_brewfile};
use serde_json::json;

const BREWFILE: &str = r##"
# Taps first.
tap "homebrew/cask"
tap "racetozero/homebrew-tap"
tap "user/repo", "https://example.com/homebrew-repo.git", trusted: true
cask_args appdir: "~/Applications", require_sha: true

brew "wget"
brew "Racetozero/Homebrew-Tap/Kiss"
brew "postgresql@17", restart_service: :changed, link: true, conflicts_with: ["postgresql@16"]
brew "x", args: ["with-foo"]

if OS.mac?
  cask "firefox", args: { appdir: "~/my-apps" }, greedy: true
  cask "crmne/tap/zapfast"
  mas "Xcode", id: 497799835
else
  brew "gcc"
end
cask "linux-only" unless OS.mac?

vscode "editorconfig.editorconfig"
go "github.com/charmbracelet/crush"
cargo "ripgrep"
uv "ruff"
flatpak "org.gimp.GIMP"
brew "ci-tool" if ENV.fetch("FERMENT_RB_TEST_UNSET_VARIABLE", "") == ""
"##;

#[test]
fn brewfile_entries_in_order() {
    let entries = load_brewfile(BREWFILE, &mac_arm()).unwrap();
    let expected = vec![
        BrewfileEntry::Tap {
            name: "homebrew/cask".into(),
            url: None,
            options: json!({}),
        },
        BrewfileEntry::Tap {
            name: "racetozero/tap".into(),
            url: None,
            options: json!({}),
        },
        BrewfileEntry::Tap {
            name: "user/repo".into(),
            url: Some("https://example.com/homebrew-repo.git".into()),
            options: json!({"trusted": true}),
        },
        BrewfileEntry::Brew {
            name: "wget".into(),
            options: json!({}),
        },
        BrewfileEntry::Brew {
            name: "racetozero/tap/kiss".into(),
            options: json!({}),
        },
        BrewfileEntry::Brew {
            name: "postgresql@17".into(),
            options: json!({"restart_service": ":changed", "link": true, "conflicts_with": ["postgresql@16"]}),
        },
        BrewfileEntry::Brew {
            name: "x".into(),
            options: json!({"args": ["with-foo"]}),
        },
        BrewfileEntry::Cask {
            token: "firefox".into(),
            options: json!({"args": {"appdir": "~/my-apps", "require_sha": true}, "greedy": true, "full_name": "firefox"}),
        },
        BrewfileEntry::Cask {
            token: "zapfast".into(),
            options: json!({"args": {"appdir": "~/Applications", "require_sha": true}, "full_name": "crmne/tap/zapfast"}),
        },
        BrewfileEntry::Mas {
            name: "Xcode".into(),
            id: 497799835,
        },
        BrewfileEntry::Vscode {
            id: "editorconfig.editorconfig".into(),
        },
        BrewfileEntry::Other {
            kind: "go".into(),
            name: "github.com/charmbracelet/crush".into(),
            options: json!({}),
        },
        BrewfileEntry::Other {
            kind: "cargo".into(),
            name: "ripgrep".into(),
            options: json!({}),
        },
        BrewfileEntry::Other {
            kind: "uv".into(),
            name: "ruff".into(),
            options: json!({}),
        },
        BrewfileEntry::Other {
            kind: "flatpak".into(),
            name: "org.gimp.GIMP".into(),
            options: json!({}),
        },
        BrewfileEntry::Brew {
            name: "ci-tool".into(),
            options: json!({}),
        },
    ];
    assert_eq!(entries, expected);

    let linux = load_brewfile(BREWFILE, &linux_x86()).unwrap();
    assert!(linux.contains(&BrewfileEntry::Brew {
        name: "gcc".into(),
        options: json!({})
    }));
    assert!(
        linux
            .iter()
            .any(|e| matches!(e, BrewfileEntry::Cask { token, .. } if token == "linux-only"))
    );
    assert!(!linux.iter().any(|e| matches!(e, BrewfileEntry::Mas { .. })));
}

#[test]
fn brewfile_errors() {
    let err = load_brewfile("mas \"Xcode\"\n", &mac_arm()).unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Invalid, 1));
    assert!(err.message.contains("needs `id:`"), "{err}");
    let err = load_brewfile("brew \"a\"\nsystem \"echo hi\"\n", &mac_arm()).unwrap_err();
    assert_eq!(err.line, 2);
    let err = load_brewfile("whalebrew_not_a_thing \"x\"\n", &mac_arm()).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
}
