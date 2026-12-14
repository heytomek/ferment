//! Formula loading, API records and `def install` against real directories.

mod common;

use std::fs;
use std::path::Path;

use common::{TempDir, fixture, install_context, linux_x86, mac_arm, mac_intel, write_script};
use ferment_rb::{ErrorKind, Host, load_formula};
use serde_json::json;

fn touch(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[test]
fn kiss_record_per_platform() {
    let src = fixture("formula/kiss.rb");
    let def = load_formula(&src, "kiss", &mac_arm()).unwrap();
    assert_eq!(
        def.to_api_record(),
        json!({
            "desc": "kiss: a fast, minimal terminal coding agent",
            "homepage": "https://github.com/racetozero/kiss",
            "license": "MIT",
            "stable_version": "0.0.48",
            "stable_url_args": ["https://github.com/racetozero/kiss/releases/download/v0.0.48/kiss-aarch64-apple-darwin.tar.gz"],
            "stable_checksum": "a82f5d45d89469c8d3b29883fe3e7d9550bcc942f168430dfefd1b61bcd83fcb",
        })
    );
    assert!(def.has_install());
    assert_eq!(def.version(), Some("0.0.48"));
    let linux = load_formula(&src, "kiss", &linux_x86()).unwrap();
    assert_eq!(
        linux.source_url(),
        Some(
            "https://github.com/racetozero/kiss/releases/download/v0.0.48/kiss-x86_64-unknown-linux-musl.tar.gz"
        )
    );
    assert_eq!(
        linux.source_sha256(),
        Some("ca520320f1e9dacf1bf76db4ccb9c50ec1011ffab204bdb1df071367411badd5")
    );
}

#[test]
fn kiss_install_moves_binary_and_leftovers() {
    let tmp = TempDir::new("kiss");
    let ctx = install_context(&tmp.0, "kiss", "0.0.48");
    write_script(&ctx.build_dir.join("kiss"));
    touch(&ctx.build_dir.join("README.md"), "readme");
    touch(&ctx.build_dir.join("LICENSE"), "mit");
    touch(&ctx.build_dir.join("extra.txt"), "extra");
    let def = load_formula(&fixture("formula/kiss.rb"), "kiss", &mac_arm()).unwrap();
    def.run_install(&ctx).unwrap();
    assert!(is_executable(&ctx.keg.join("bin/kiss")));
    assert_eq!(
        fs::read_to_string(ctx.keg.join("share/kiss/extra.txt")).unwrap(),
        "extra"
    );
    assert!(ctx.build_dir.join("README.md").exists());
    assert!(ctx.build_dir.join("LICENSE").exists());
    assert!(!ctx.keg.join("share/kiss/README.md").exists());
    assert!(!ctx.build_dir.join("kiss").exists());
    assert_eq!(def.caveats(&ctx).unwrap(), None);
}

#[test]
fn vault_install_writes_completions_with_opt_paths() {
    let tmp = TempDir::new("vault");
    let ctx = install_context(&tmp.0, "vault", "2.2.2");
    write_script(&ctx.build_dir.join("vault"));
    let def = load_formula(&fixture("formula/vault.rb"), "vault", &mac_arm()).unwrap();
    def.run_install(&ctx).unwrap();
    let opt = ctx
        .homebrew_prefix
        .join("opt/vault/bin")
        .display()
        .to_string();
    assert!(is_executable(&ctx.keg.join("bin/vault")));
    assert_eq!(
        fs::read_to_string(ctx.keg.join("etc/bash_completion.d/vault")).unwrap(),
        format!("complete -C {opt}/vault vault\n")
    );
    let zsh = r#"#compdef vault
local -a matches
matches=( ${(f)"$(COMP_LINE="$words" COMP_POINT=$(( 1 + ${#${(j. .)words[1,CURRENT-1]}} + $#PREFIX )) OPT/vault)"} )
compadd -Q -S '' -a matches
"#;
    assert_eq!(
        fs::read_to_string(ctx.keg.join("share/zsh/site-functions/_vault")).unwrap(),
        zsh.replace("OPT", &opt)
    );
    let fish = r#"function __complete_vault
    set -lx COMP_LINE (commandline -cp)
    test -z (commandline -ct)
    and set COMP_LINE "$COMP_LINE "
    OPT/vault
end
complete -f -c vault -a "(__complete_vault)"
"#;
    assert_eq!(
        fs::read_to_string(ctx.keg.join("share/fish/vendor_completions.d/vault.fish")).unwrap(),
        fish.replace("OPT", &opt)
    );
}

#[test]
fn vault_service_record() {
    let def = load_formula(&fixture("formula/vault.rb"), "vault", &mac_arm()).unwrap();
    let rec = def.to_api_record();
    assert_eq!(rec["conflicts"], json!([["vault"]]));
    assert_eq!(
        rec["service_run_args"],
        json!([["$HOMEBREW_PREFIX/opt/vault/bin/vault", "server", "-dev"]])
    );
    assert_eq!(
        rec["service_args"],
        json!([
            [":run_type", ":immediate"],
            [":working_dir", "$HOMEBREW_PREFIX/var"],
            [":log_path", "$HOMEBREW_PREFIX/var/log/vault.log"],
            [":error_log_path", "$HOMEBREW_PREFIX/var/log/vault.log"],
            [":keep_alive", {":successful_exit": false}],
        ])
    );
}

#[test]
fn flux_define_method_install_generates_completions() {
    let tmp = TempDir::new("flux");
    let ctx = install_context(&tmp.0, "flux", "2.10.2");
    let flux = ctx.build_dir.join("flux");
    fs::write(&flux, "#!/bin/sh\necho \"SHELL=$SHELL args=$*\"\n").unwrap();
    fs::set_permissions(&flux, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for host in [mac_arm(), linux_x86()] {
        let def = load_formula(&fixture("formula/flux.rb"), "flux", &host).unwrap();
        assert!(def.has_install());
    }
    let def = load_formula(&fixture("formula/flux.rb"), "flux", &mac_arm()).unwrap();
    def.run_install(&ctx).unwrap();
    let read = |p: &str| fs::read_to_string(ctx.keg.join(p)).unwrap();
    assert_eq!(
        read("etc/bash_completion.d/flux"),
        "SHELL=bash args=completion bash\n"
    );
    assert_eq!(
        read("share/zsh/site-functions/_flux"),
        "SHELL=zsh args=completion zsh\n"
    );
    assert_eq!(
        read("share/fish/vendor_completions.d/flux.fish"),
        "SHELL=fish args=completion fish\n"
    );
}

#[test]
fn bun_env_reaches_completion_command() {
    let tmp = TempDir::new("bun");
    let ctx = install_context(&tmp.0, "bun", "1.4.5");
    let bun = ctx.build_dir.join("bun");
    fs::write(&bun, "#!/bin/sh\necho \"$BUN_INSTALL $*\"\n").unwrap();
    fs::set_permissions(&bun, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let def = load_formula(&fixture("formula/bun.rb"), "bun", &mac_intel()).unwrap();
    assert_eq!(
        def.source_url(),
        Some("https://github.com/oven-sh/bun/releases/download/bun-v1.4.5/bun-darwin-x64.zip"),
        "avx2 picks the non-baseline build"
    );
    def.run_install(&ctx).unwrap();
    let bin = ctx.keg.join("bin").display().to_string();
    assert_eq!(
        fs::read_to_string(ctx.keg.join("etc/bash_completion.d/bun")).unwrap(),
        format!("{bin} completions bash\n")
    );
}

#[test]
fn pulumi_installs_glob_and_captures_shell_output() {
    let tmp = TempDir::new("pulumi");
    let ctx = install_context(&tmp.0, "pulumi", "3.280.0");
    let p = ctx.build_dir.join("pulumi");
    fs::write(&p, "#!/bin/sh\necho \"gen $*\"\n").unwrap();
    fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    touch(&ctx.build_dir.join("pulumi-language-go"), "x");
    let def = load_formula(&fixture("formula/pulumi.rb"), "pulumi", &linux_x86()).unwrap();
    def.run_install(&ctx).unwrap();
    assert!(ctx.keg.join("bin/pulumi-language-go").exists());
    assert_eq!(
        fs::read_to_string(ctx.keg.join("etc/bash_completion.d/pulumi.bash")).unwrap(),
        "gen gen-completion bash\n"
    );
}

#[test]
fn tonepush_version_comes_from_url() {
    let src = fixture("formula/tonepush.rb");
    let def = load_formula(&src, "tonepush", &mac_arm()).unwrap();
    assert_eq!(def.version(), Some("0.13.0"));
    let rec = def.to_api_record();
    assert_eq!(rec["stable_version"], json!("0.13.0"));
    assert_eq!(rec["stable_dependencies"], json!([":macos"]));
    assert!(rec.get("incompatible").is_none());
    let linux = load_formula(&src, "tonepush", &linux_x86())
        .unwrap()
        .to_api_record();
    assert_eq!(linux["incompatible"], json!(true));
}

#[test]
fn records_keg_only_deprecation_and_tap_dependencies() {
    let keg_only = load_formula(&fixture("formula/flux@2.1.rb"), "flux@2.1", &mac_arm())
        .unwrap()
        .to_api_record();
    assert_eq!(keg_only["keg_only_args"], json!([":versioned_formula"]));
    let dep = load_formula(&fixture("formula/tf2pulumi.rb"), "tf2pulumi", &mac_arm())
        .unwrap()
        .to_api_record();
    assert_eq!(dep["deprecate_args"][":date"], json!("2023-06-18"));
    let enos = load_formula(&fixture("formula/enos.rb"), "enos", &linux_x86())
        .unwrap()
        .to_api_record();
    assert_eq!(
        enos["stable_dependencies"],
        json!(["hashicorp/tap/terraform"])
    );
}

#[test]
fn conditional_caveats_follow_the_host() {
    let src = fixture("formula/consul-terraform-sync.rb");
    let arm = load_formula(&src, "consul-terraform-sync", &mac_arm())
        .unwrap()
        .to_api_record();
    assert!(
        arm["caveats"]
            .as_str()
            .unwrap()
            .starts_with("The darwin_arm64 architecture is not supported")
    );
    let intel = load_formula(&src, "consul-terraform-sync", &mac_intel())
        .unwrap()
        .to_api_record();
    assert!(intel.get("caveats").is_none());
}

#[test]
fn mqtt_alive_daemon_etc_install_keeps_changed_config() {
    let tmp = TempDir::new("mqtt");
    let ctx = install_context(&tmp.0, "mqtt-alive-daemon", "0.4.2");
    let def = load_formula(
        &fixture("formula/mqtt-alive-daemon.rb"),
        "mqtt-alive-daemon",
        &mac_arm(),
    )
    .unwrap();
    write_script(&ctx.build_dir.join("mqtt-alive-daemon"));
    touch(&ctx.build_dir.join("config.yaml.example"), "new\n");
    let existing = ctx
        .homebrew_prefix
        .join("etc/mqtt-alive-daemon/config.yaml.example");
    touch(&existing, "edited by the user\n");
    def.run_install(&ctx).unwrap();
    assert_eq!(
        fs::read_to_string(&existing).unwrap(),
        "edited by the user\n"
    );
    assert_eq!(
        fs::read_to_string(existing.with_file_name("config.yaml.example.default")).unwrap(),
        "new\n"
    );
    let caveats = def.caveats(&ctx).unwrap().unwrap();
    assert!(caveats.starts_with("Create your config before starting the service:\n"));
}

#[test]
fn cww_mac_install_links_into_the_app_bundle() {
    let tmp = TempDir::new("cww-mac");
    let ctx = install_context(&tmp.0, "cww", "0.21.0");
    let app = ctx.build_dir.join("Chat with Work.app/Contents/MacOS");
    write_script(&app.join("cww"));
    write_script(&app.join("cww-app"));
    for doc in ["README.md", "PROTOCOL.md", "SECURITY.md"] {
        touch(&ctx.build_dir.join(doc), doc);
    }
    let def = load_formula(&fixture("formula/cww.rb"), "cww", &mac_arm()).unwrap();
    assert_eq!(
        def.to_api_record()["stable_dependencies"],
        json!([{":macos": [":ventura"]}])
    );
    def.run_install(&ctx).unwrap();
    let link = ctx.keg.join("bin/cww");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../Chat with Work.app/Contents/MacOS/cww")
    );
    assert!(is_executable(&link));
    assert!(ctx.keg.join("share/doc/cww/SECURITY.md").exists());
    let caveats = def.caveats(&ctx).unwrap().unwrap();
    assert!(caveats.contains(&format!(
        "Linux: add {}/share to XDG_DATA_DIRS",
        ctx.homebrew_prefix.display()
    )));
}

#[test]
fn cww_linux_install_writes_env_script_and_edits_desktop_file() {
    let tmp = TempDir::new("cww-linux");
    let ctx = install_context(&tmp.0, "cww", "0.21.0");
    write_script(&ctx.build_dir.join("cww"));
    write_script(&ctx.build_dir.join("cww-app"));
    touch(&ctx.build_dir.join("browser-engine/lib.so"), "so");
    touch(
        &ctx.build_dir.join("cww-app.desktop"),
        "[Desktop Entry]\nExec=cww-app\n",
    );
    touch(&ctx.build_dir.join("cww-app.svg"), "<svg/>");
    for doc in ["README.md", "PROTOCOL.md", "SECURITY.md"] {
        touch(&ctx.build_dir.join(doc), doc);
    }
    let def = load_formula(&fixture("formula/cww.rb"), "cww", &linux_x86()).unwrap();
    assert_eq!(
        def.to_api_record()["stable_dependencies"],
        json!(["alsa-lib", "pipewire"])
    );
    def.run_install(&ctx).unwrap();
    let prefix = ctx.homebrew_prefix.display();
    assert_eq!(
        fs::read_to_string(ctx.keg.join("bin/cww-app")).unwrap(),
        format!(
            "#!/bin/bash\nLD_LIBRARY_PATH=\"{prefix}/opt/alsa-lib/lib:{prefix}/opt/pipewire/lib\" exec \"{}\"  \"$@\"\n",
            ctx.keg.join("libexec/cww-app").display()
        )
    );
    assert_eq!(
        fs::read_to_string(ctx.keg.join("share/applications/cww-app.desktop")).unwrap(),
        format!("[Desktop Entry]\nExec={prefix}/opt/cww/bin/cww-app\n")
    );
    assert_eq!(
        fs::read_link(ctx.keg.join("libexec/cww")).unwrap(),
        Path::new("../bin/cww")
    );
    assert!(
        ctx.keg
            .join("libexec/chatwithwork/browser-engine/lib.so")
            .exists()
    );
    assert!(
        ctx.keg
            .join("share/icons/hicolor/scalable/apps/cww-app.svg")
            .exists()
    );
}

const INLINE: &str = r##"
# frozen_string_literal: true

class Demo < Formula
  desc "Demo"
  homepage "https://example.com"
  url "https://example.com/demo-1.2.3.tar.gz", using: :nounzip
  sha256 "abc"
  license any_of: ["MIT", "Apache-2.0"]
  revision 2
  depends_on "pkgconf" => :build
  depends_on "zlib"
  depends_on "llvm" => [:test, :build]
  depends_on arch: :arm64
  uses_from_macos "curl"
  uses_from_macos "bison" => :build, since: :sonoma
  conflicts_with "a", "b", because: "both install `demo`"

  bottle do
    root_url "https://ghcr.io/v2/example"
    rebuild 1
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "s15"
    sha256 cellar: :any, arm64_sonoma: "s14"
    sha256 x86_64_linux: "linux"
  end

  NAMES = %w[one two].freeze

  def helper(prefix_word = "x", *rest)
    "#{prefix_word}-#{rest.join("+")}"
  end

  def caveats
    case Hardware::CPU.arch
    when :arm64 then "arm #{helper("a", 1, 2)} #{NAMES.map(&:upcase).join(",")}"
    else "intel"
    end
  end
end
"##;

#[test]
fn inline_formula_dependencies_license_and_bottle() {
    let def = load_formula(INLINE, "demo", &mac_arm()).unwrap();
    let rec = def.to_api_record();
    assert_eq!(rec["license"], json!({":any_of": ["MIT", "Apache-2.0"]}));
    assert_eq!(rec["revision"], json!(2));
    assert_eq!(
        rec["stable_url_args"],
        json!(["https://example.com/demo-1.2.3.tar.gz", {":using": ":nounzip"}])
    );
    assert_eq!(rec["stable_version"], json!("1.2.3"));
    assert_eq!(
        rec["stable_dependencies"],
        // Declaration order, as brew's `info` and `deps` list tap formula dependencies.
        json!([{"pkgconf": ":build"}, "zlib", {"llvm": [":build", ":test"]}, {":arch": [":arm64"]}])
    );
    assert_eq!(
        rec["stable_uses_from_macos"],
        json!([["curl"], [{"bison": ":build", ":since": ":sonoma"}]])
    );
    assert_eq!(
        rec["conflicts"],
        json!([["a", {":because": "both install `demo`"}], ["b", {":because": "both install `demo`"}]])
    );
    assert_eq!(rec["bottle_checksum"], json!("s15"));
    assert!(rec.get("bottle_cellar").is_none());
    assert_eq!(rec["bottle_rebuild"], json!(1));
    assert_eq!(rec["bottle_root_url"], json!("https://ghcr.io/v2/example"));
    assert_eq!(rec["caveats"], json!("arm a-1+2 ONE,TWO"));
    assert!(rec.get("incompatible").is_none());

    // macOS 26 has no exact bottle: the newest older one of the same arch is used.
    let tahoe = Host {
        macos_version: Some((26, 0)),
        ..mac_arm()
    };
    let rec = load_formula(INLINE, "demo", &tahoe)
        .unwrap()
        .to_api_record();
    assert_eq!(rec["bottle_checksum"], json!("s15"));
    assert_eq!(rec["bottle_tag"], json!(":arm64_sequoia"));
    let sonoma = Host {
        macos_version: Some((14, 3)),
        ..mac_arm()
    };
    let rec = load_formula(INLINE, "demo", &sonoma)
        .unwrap()
        .to_api_record();
    assert_eq!(
        (rec["bottle_checksum"].clone(), rec["bottle_cellar"].clone()),
        (json!("s14"), json!(":any"))
    );
    let rec = load_formula(INLINE, "demo", &linux_x86())
        .unwrap()
        .to_api_record();
    assert_eq!(rec["bottle_checksum"], json!("linux"));
    assert_eq!(rec["incompatible"], json!(true), "depends_on arch: :arm64");
    assert_eq!(rec["caveats"], json!("intel"));
}

#[test]
fn unsupported_construct_names_line_and_fix() {
    let src = "class Demo < Formula\n  url \"https://x/demo-1.0.tgz\"\n  def install\n    system \"npm\", \"install\", *std_foo_args\n  end\nend\n";
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    let tmp = TempDir::new("unsupported");
    let ctx = install_context(&tmp.0, "demo", "1.0");
    let err = def.run_install(&ctx).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert_eq!(err.line, 4);
    let msg = err.to_string();
    assert!(msg.starts_with("line 4: `std_foo_args`"), "{msg}");
    assert!(
        msg.contains("not supported by ferment's Ruby subset"),
        "{msg}"
    );
    assert!(
        msg.ends_with("update with `fm self-update`, or report the construct"),
        "{msg}"
    );

    let err = load_formula(
        "class Demo < Formula\n  x = Foo.bar\nend\n",
        "demo",
        &mac_arm(),
    )
    .unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Unsupported, 2));
    assert!(err.message.contains("the constant `Foo`"), "{err}");

    let err = load_formula(
        "class Demo < Formula\n  bin.install \"x\"\nend\n",
        "demo",
        &mac_arm(),
    )
    .unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Invalid, 2));
    assert!(
        err.message.contains("may only run inside `def install`"),
        "{err}"
    );

    // A class body that edits a file outside the keg is refused while loading.
    for body in [
        r#"rewrite_shebang [/\A/, 1, "x"], "/tmp/f""#,
        r#"inreplace "/tmp/f", "a", "b""#,
        r#"virtualenv_create "/tmp/venv""#,
    ] {
        let err = load_formula(
            &format!("class Demo < Formula\n  {body}\nend\n"),
            "demo",
            &mac_arm(),
        )
        .unwrap_err();
        assert!(
            err.message.contains("may only run inside `def install`"),
            "{body}: {err}"
        );
    }

    let err = load_formula(
        "class Demo < Formula\n  odie \"no #{OS.kernel_name}\"\nend\n",
        "demo",
        &linux_x86(),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "line 2: no Linux");

    let err = load_formula(
        "class Demo < Formula\n  if true\nend\n",
        "demo",
        &linux_x86(),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Syntax);
}

#[test]
fn missing_install_source_is_reported() {
    let tmp = TempDir::new("missing");
    let ctx = install_context(&tmp.0, "kiss", "0.0.48");
    let def = load_formula(&fixture("formula/kiss.rb"), "kiss", &mac_arm()).unwrap();
    let err = def.run_install(&ctx).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Io);
    assert!(
        err.message
            .starts_with("cannot install `kiss`: it does not exist in "),
        "{err}"
    );
}

#[test]
fn public_types_are_thread_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ferment_rb::FormulaDef>();
    assert_send_sync::<ferment_rb::CaskDef>();
    assert_send_sync::<ferment_rb::BrewfileEntry>();
    assert_send_sync::<ferment_rb::Error>();
}

#[test]
fn post_install_is_flagged_and_runs() {
    let src = "class Demo < Formula\n  url \"https://x/demo-1.0.tgz\"\n  def install\n    bin.mkpath\n  end\n  def post_install\n    (var/\"demo\").mkpath\n  end\nend\n";
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    assert_eq!(def.to_api_record()["post_install_defined"], json!(true));
    assert!(def.has_post_install());
    let tmp = TempDir::new("post-install");
    let ctx = install_context(&tmp.0, "demo", "1.0");
    def.run_install(&ctx).unwrap();
    def.run_post_install(&ctx).unwrap();
    assert!(ctx.homebrew_prefix.join("var/demo").is_dir());
    let plain = load_formula(&fixture("formula/kiss.rb"), "kiss", &mac_arm()).unwrap();
    assert!(plain.to_api_record().get("post_install_defined").is_none());
    plain.run_post_install(&ctx).unwrap();
}

#[test]
fn syntax_errors_suggest_updating() {
    let err = load_formula(
        "class Demo < Formula\n  foo(1,, 2)\nend\n",
        "demo",
        &mac_arm(),
    )
    .unwrap_err();
    assert_eq!((err.kind, err.line), (ErrorKind::Syntax, 2));
    assert!(err.message.starts_with("unexpected `,`"), "{err}");
    assert!(
        err.message
            .ends_with("update with `fm self-update`, or report the construct"),
        "{err}"
    );
}

/// brew's `std_*_args` lists (`Formula#std_configure_args` and friends).
#[test]
fn std_args_match_brew() {
    let src = r#"class Demo < Formula
  url "https://x/demo-1.0.tgz"
  def caveats
    [std_configure_args, std_cmake_args, std_cargo_args, std_go_args(ldflags: "-X main.v=1"), std_meson_args].map { |a| a.join(" ") }.join("\n")
  end
end
"#;
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    let tmp = TempDir::new("std-args");
    let mut ctx = install_context(&tmp.0, "demo", "1.0");
    ctx.env.push(("MAKEFLAGS".into(), "-j8".into()));
    let text = def.caveats(&ctx).unwrap().unwrap();
    let keg = ctx.keg.display().to_string();
    let prefix = ctx.homebrew_prefix.display().to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        format!("--disable-debug --disable-dependency-tracking --prefix={keg} --libdir={keg}/lib")
    );
    assert_eq!(
        lines[1],
        format!(
            "-DCMAKE_INSTALL_PREFIX={keg} -DCMAKE_INSTALL_LIBDIR=lib -DCMAKE_BUILD_TYPE=Release -DCMAKE_FIND_FRAMEWORK=LAST -DCMAKE_VERBOSE_MAKEFILE=ON -DCMAKE_PROJECT_TOP_LEVEL_INCLUDES={prefix}/var/ferment/cmake/trap_fetchcontent_provider.cmake -Wno-author -DBUILD_TESTING=OFF -DCCACHE_FOUND=OFF"
        )
    );
    assert_eq!(lines[2], format!("--jobs 8 --locked --root={keg} --path=."));
    assert_eq!(
        lines[3],
        format!("-trimpath -o={keg}/bin/demo -ldflags=-s -w -X main.v=1")
    );
    assert_eq!(
        lines[4],
        format!("--prefix={keg} --libdir=lib --buildtype=release --wrap-mode=nofallback")
    );
}

/// `resource "x" do ... end` is collected for the platform, and during
/// install `resource("x").stage` copies the unpacked resource into a fresh
/// directory (block form) or into a target directory.
#[test]
fn resources_stage_like_brew() {
    let src = r#"class Demo < Formula
  url "https://x/demo-1.0.tgz"
  resource "extra" do
    url "https://x/extra-2.3.tar.gz"
    sha256 "aa"
  end
  on_linux do
    resource "linux-only" do
      url "https://x/l-1.tar.gz"
    end
  end
  head do
    resource "head-only" do
      url "https://x/h-1.tar.gz"
    end
  end
  def install
    resource("extra").stage do
      (prefix/"block").install "data.txt"
    end
    resource("extra").stage(buildpath/"copy")
    (prefix/"v").write resource("extra").version.to_s
    resources.each { |r| (prefix/"names").write r.name }
  end
end
"#;
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    let names: Vec<&str> = def.resources().iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["extra"]);
    assert_eq!(def.resources()[0].version, "2.3");
    assert_eq!(def.resources()[0].sha256.as_deref(), Some("aa"));
    let tmp = TempDir::new("resources");
    let mut ctx = install_context(&tmp.0, "demo", "1.0");
    let unpacked = tmp.0.join("resource--extra");
    std::fs::create_dir_all(&unpacked).unwrap();
    std::fs::write(unpacked.join("data.txt"), "hi").unwrap();
    ctx.resources.push(ferment_rb::StagedResource {
        spec: def.resources()[0].clone(),
        archive: tmp.0.join("extra.tar.gz"),
        dir: unpacked.clone(),
    });
    def.run_install(&ctx).unwrap();
    assert_eq!(
        std::fs::read_to_string(ctx.keg.join("block/data.txt")).unwrap(),
        "hi"
    );
    assert!(ctx.build_dir.join("copy/data.txt").is_file());
    assert!(
        unpacked.join("data.txt").is_file(),
        "staging copies, so a resource stages twice"
    );
    assert_eq!(std::fs::read_to_string(ctx.keg.join("v")).unwrap(), "2.3");
    assert_eq!(
        std::fs::read_to_string(ctx.keg.join("names")).unwrap(),
        "extra"
    );
}

/// A formula that requires a base class from its tap: the base body defines
/// methods (its stanzas set only the base class, as in brew), class methods (`class << self`, `def self.x`) see the class name,
/// `super` reaches the base method, `attr_reader` reads the ivar, and the
/// base's `initialize` runs.
#[test]
fn tap_base_classes_load_like_brew() {
    let tmp = TempDir::new("tap-classes");
    let tap = tmp.0.join("homebrew-demo");
    std::fs::create_dir_all(tap.join("Formula")).unwrap();
    std::fs::create_dir_all(tap.join("Abstract")).unwrap();
    std::fs::write(
        tap.join("Abstract/base.rb"),
        r##"class AbstractTool < Formula
  homepage "https://example.com/base"
  def initialize(*)
    super
    @flavor = self.class.flavor || "plain"
  end
  attr_reader :flavor
  def caveats
    "#{label} #{flavor}"
  end
  def label
    "base"
  end
  class << self
    attr_reader :major
    def flavor(val = T.unsafe(nil))
      return @flavor_set if val.nil?
      @flavor_set = val
    end
    def init
      m = /(\w+)AT(\d)/.match(name)
      @major = m[2]
      depends_on "dep@#{@major}"
    end
  end
end
"##,
    )
    .unwrap();
    let main = tap.join("Formula/tool@3.rb");
    let source = r##"require File.expand_path("../Abstract/base", __dir__)
class ToolAT3 < AbstractTool
  init
  desc "Demo"
  url "https://example.com/tool-3.0.tar.gz"
  def label
    "child+" + super
  end
end
"##;
    std::fs::write(&main, source).unwrap();
    let def = ferment_rb::load_formula_file(source, &main, &tap, "tool@3", &mac_arm()).unwrap();
    let record = def.to_api_record();
    // As in brew, a base class's stanzas belong to the base class.
    assert_eq!(record["homepage"], serde_json::Value::Null);
    assert_eq!(record["stable_dependencies"][0], "dep@3", "{record}");
    let ctx = install_context(&tmp.0, "tool@3", "3.0");
    assert_eq!(
        def.caveats(&ctx).unwrap().as_deref(),
        Some("child+base plain")
    );
    // A require outside the tap is refused.
    let outside =
        "require File.expand_path(\"../../../etc/x\", __dir__)\nclass ToolAT3 < Formula\nend\n";
    let err =
        ferment_rb::load_formula_file(outside, &main, &tap, "tool@3", &mac_arm()).unwrap_err();
    assert!(err.message.contains("not a file of this tap"), "{err}");
}

/// Modules: module functions, `include` of instance methods, `prepend`
/// as a no-op, and requirement classes named like brew's Requirement#name.
#[test]
fn modules_and_requirement_classes() {
    let src = r##"module Helpers
  def self.flavor
    "mint"
  end
  def greet
    "hi #{Helpers.flavor}"
  end
end
class MacfuseRequirement < Requirement
end
class << Hardware::CPU
  prepend Helpers
end
class Demo < Formula
  include Helpers
  url "https://x/demo-1.0.tgz"
  depends_on MacfuseRequirement
  depends_on EmacsRequirement => "24.1" if false
  def caveats
    greet
  end
end
"##;
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    assert_eq!(def.to_api_record()["stable_dependencies"][0], ":macfuse");
    let tmp = TempDir::new("modules");
    let ctx = install_context(&tmp.0, "demo", "1.0");
    assert_eq!(def.caveats(&ctx).unwrap().as_deref(), Some("hi mint"));
}

/// Objects of tap classes: `.new` runs `initialize`, each object keeps its
/// own instance variables, methods call each other through `self`, and
/// JSON.parse reads the config file the class reads.
#[test]
fn tap_class_instances() {
    let tmp = TempDir::new("objects");
    let tap = tmp.0.join("homebrew-demo");
    std::fs::create_dir_all(tap.join("Formula")).unwrap();
    std::fs::create_dir_all(tap.join("configs")).unwrap();
    std::fs::write(
        tap.join("configs/tool.json"),
        r##"{"version": "2.5", "url": "https://x/tool-2.5.tgz", "sha256": "ab"}"##,
    )
    .unwrap();
    std::fs::write(
        tap.join("Formula/config.rb"),
        r##"require "json"
class ConfigProvider
  DIR = File.join(File.dirname(__FILE__), "..", "configs")
  attr_reader :data
  def initialize(name)
    @data = JSON.parse(File.read(File.join(DIR, "#{name}.json")))
  end
  def version
    data["version"]
  end
  def url
    @data["url"]
  end
  def describe
    "v#{version}"
  end
end
"##,
    )
    .unwrap();
    let main = tap.join("Formula/tool.rb");
    let source = r##"require_relative "config"
class Tool < Formula
  $config = ConfigProvider.new("tool")
  other = ConfigProvider.new("tool")
  desc $config.describe
  version $config.version
  url $config.url
  sha256 $config.data["sha256"]
end
"##;
    std::fs::write(&main, source).unwrap();
    let def = ferment_rb::load_formula_file(source, &main, &tap, "tool", &mac_arm()).unwrap();
    let record = def.to_api_record();
    assert_eq!(record["desc"], "v2.5");
    assert_eq!(def.version(), Some("2.5"));
    assert_eq!(def.source_url(), Some("https://x/tool-2.5.tgz"));
    assert_eq!(def.source_sha256(), Some("ab"));
}

/// brew's rewrite_shebang with detected_node_shebang: the first line points
/// at the node formula's opt bin, the file keeps its mode.
#[test]
fn rewrite_node_shebang() {
    let src = r##"class Demo < Formula
  include Language::Node::Shebang
  url "https://x/demo-1.0.tgz"
  depends_on "node"
  def install
    (bin/"tool").write "#!/usr/bin/env node\nconsole.log(1)\n"
    chmod 0755, bin/"tool"
    rewrite_shebang detected_node_shebang, bin/"tool"
  end
end
"##;
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    let tmp = TempDir::new("shebang");
    let ctx = install_context(&tmp.0, "demo", "1.0");
    def.run_install(&ctx).unwrap();
    let text = std::fs::read_to_string(ctx.keg.join("bin/tool")).unwrap();
    let expected = format!(
        "#!{}/opt/node/bin/node\nconsole.log(1)\n",
        ctx.homebrew_prefix.display()
    );
    assert_eq!(text, expected);
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        std::fs::metadata(ctx.keg.join("bin/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}
