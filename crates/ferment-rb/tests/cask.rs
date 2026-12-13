//! Cask loading and `raw_artifacts` records.

mod common;

use common::{fixture, linux_x86, mac_arm, mac_intel};
use ferment_rb::{ErrorKind, load_cask};
use serde_json::json;

#[test]
fn vagrant_cask_matches_the_api_record_shape() {
    let def = load_cask(
        &fixture("cask/hashicorp-vagrant.rb"),
        "hashicorp-vagrant",
        &mac_arm(),
    )
    .unwrap();
    assert_eq!(
        def.to_api_record(),
        json!({
            "version": "2.4.9",
            "sha256": "8de08bd435ef8ae0fc5fbd6acefa9c68e62fb898c5ae0fbdacd26853bea9d4d6",
            "url_args": ["https://releases.hashicorp.com/vagrant/2.4.9/vagrant_2.4.9_darwin_arm64.dmg"],
            "names": ["Vagrant"],
            "desc": "Development environment",
            "homepage": "https://www.vagrantup.com/",
            "depends_on_args": {":macos": ":any"},
            // Homebrew sorts artifacts: uninstall, pkg, ..., zap.
            "raw_artifacts": [
                [":uninstall", {":script": {":executable": "uninstall.tool", ":input": ["Yes"], ":sudo": true}, ":pkgutil": "com.vagrant.vagrant"}],
                [":pkg", ["vagrant.pkg"]],
                [":zap", {":trash": "~/.vagrant.d"}],
            ],
        })
    );
    let intel = load_cask(
        &fixture("cask/hashicorp-vagrant.rb"),
        "hashicorp-vagrant",
        &mac_intel(),
    )
    .unwrap()
    .to_api_record();
    assert_eq!(
        intel["url_args"],
        json!(["https://releases.hashicorp.com/vagrant/2.4.9/vagrant_2.4.9_darwin_amd64.dmg"])
    );
}

#[test]
fn chat_with_work_caveats_use_appdir_placeholder() {
    let rec = load_cask(
        &fixture("cask/chat-with-work.rb"),
        "chat-with-work",
        &mac_arm(),
    )
    .unwrap()
    .to_api_record();
    assert_eq!(
        rec["names"],
        json!(["Chat with Work Desktop", "Chat with Work"])
    );
    assert_eq!(
        rec["depends_on_args"],
        json!({":formula": ["crmne/tap/cww"], ":macos": ":ventura"})
    );
    assert_eq!(
        rec["raw_artifacts"],
        json!([[":app", ["Chat with Work.app"]], [":zap", {":trash": "~/Library/LaunchAgents/com.chatwithwork.cww-app.plist"}]])
    );
    assert!(
        rec["raw_caveats"]
            .as_str()
            .unwrap()
            .ends_with("  \"$APPDIR/Chat with Work.app/Contents/MacOS/cww\" daemon uninstall\n"),
        "{rec}"
    );
    let old_mac = ferment_rb::Host {
        macos_version: Some((12, 7)),
        ..mac_arm()
    };
    assert_eq!(
        load_cask(
            &fixture("cask/chat-with-work.rb"),
            "chat-with-work",
            &old_mac
        )
        .unwrap()
        .to_api_record()["incompatible"],
        json!(true)
    );
}

#[test]
fn tonepush_conditional_caveats_compare_versions() {
    let src = fixture("cask/tonepush.rb");
    let rec = load_cask(&src, "tonepush", &mac_arm())
        .unwrap()
        .to_api_record();
    assert_eq!(
        rec["raw_caveats"],
        json!("Quit HX Edit before connecting; only one editor can hold the device.\n")
    );
    let old = src.replace("version \"0.13.0\"", "version \"0.5.0\"");
    let rec = load_cask(&old, "tonepush", &mac_arm())
        .unwrap()
        .to_api_record();
    let caveats = rec["raw_caveats"].as_str().unwrap();
    assert!(caveats.starts_with("Quit HX Edit before connecting; only one editor can hold the device.\n\nThis build is not notarized"), "{caveats}");
}

#[test]
fn macos_only_casks_are_incompatible_on_linux() {
    let rec = load_cask(
        &fixture("cask/hashicorp-boundary-desktop.rb"),
        "hashicorp-boundary-desktop",
        &linux_x86(),
    )
    .unwrap()
    .to_api_record();
    assert_eq!(rec["incompatible"], json!(true));
    assert!(rec.get("url_args").is_none());
    assert_eq!(rec["raw_artifacts"], json!([]));
}

const INLINE: &str = r##"
cask "demo" do
  arch arm: "arm64", intel: "x64"

  version "1.2.3,45"
  sha256 arm:   "aaa",
         intel: "bbb"

  url "https://example.com/#{version.csv.first}/Demo-#{arch}.dmg",
      verified: "example.com/",
      user_agent: :fake
  name "Demo"
  desc "Demo app"
  homepage "https://example.com"

  auto_updates true
  conflicts_with cask: "demo@beta"
  container nested: "Demo.dmg"
  depends_on macos: ">= :sonoma"
  depends_on arch: :arm64

  zap trash: ["~/Library/Demo", "#{appdir}/Demo.app"]
  binary "#{appdir}/Demo.app/Contents/MacOS/demo", target: "demo"
  generate_completions_from_executable "demo", "completion"
  app "Demo.app"
  uninstall quit: "com.example.demo", delete: "/Library/Demo"

  postflight do
    system_command "/usr/bin/true"
  end

  caveats do
    requires_rosetta
  end
end
"##;

#[test]
fn inline_cask_record() {
    let def = load_cask(INLINE, "demo", &mac_arm()).unwrap();
    assert_eq!(def.ruby_blocks(), ["postflight"]);
    assert_eq!(
        def.to_api_record(),
        json!({
            "version": "1.2.3,45",
            "sha256": "aaa",
            "url_args": ["https://example.com/1.2.3/Demo-arm64.dmg"],
            "url_kwargs": {":user_agent": ":fake"},
            "names": ["Demo"],
            "desc": "Demo app",
            "homepage": "https://example.com",
            "auto_updates": true,
            "conflicts_with_args": {":cask": ["demo@beta"]},
            "container_args": {":nested": "Demo.dmg"},
            "depends_on_args": {":macos": ":sonoma", ":arch": ":arm64"},
            "caveats_rosetta": true,
            "raw_artifacts": [
                [":uninstall", {":quit": "com.example.demo", ":delete": "/Library/Demo"}],
                [":app", ["Demo.app"]],
                [":binary", ["$APPDIR/Demo.app/Contents/MacOS/demo"], {":target": "demo"}],
                [":generate_completions_from_executable", ["demo", "completion"], {":shells": [":bash", ":zsh", ":fish"]}],
                [":postflight", ":empty_block"],
                [":zap", {":trash": ["~/Library/Demo", "$APPDIR/Demo.app"]}],
            ],
        })
    );
    let intel = load_cask(INLINE, "demo", &mac_intel())
        .unwrap()
        .to_api_record();
    assert_eq!(intel["sha256"], json!("bbb"));
    assert_eq!(
        intel["url_args"],
        json!(["https://example.com/1.2.3/Demo-x64.dmg"])
    );
    assert_eq!(
        intel["incompatible"],
        json!(true),
        "depends_on arch: :arm64 and macOS 14 >= sonoma"
    );
}

#[test]
fn cask_errors_name_the_problem() {
    let err = load_cask(
        "cask \"other\" do\n  version \"1\"\nend\n",
        "demo",
        &mac_arm(),
    )
    .unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Invalid, 1));
    assert!(
        err.message.contains("Rename the file to `other.rb`"),
        "{err}"
    );
    let err = load_cask(
        "cask \"demo\" do\n  language \"en\" do\n  end\nend\n",
        "demo",
        &mac_arm(),
    )
    .unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Unsupported, 2));
    let err = load_cask("version \"1\"\n", "demo", &mac_arm()).unwrap_err();
    assert!(
        err.message.contains("no `cask \"demo\" do ... end` block"),
        "{err}"
    );
}
