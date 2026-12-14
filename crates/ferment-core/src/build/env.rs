//! The build environment of a source build: a port of brew's superenv
//! (`extend/ENV/super.rb` and its macOS and Linux parts) and of the staging
//! environment (`Formula#stage`, `common_sandbox_env`,
//! `PackageManagerCache.env`).

use crate::config::Config;
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// A dependency as the build sees it.
#[derive(Debug, Clone)]
pub struct Dep {
    pub name: String,
    /// `<prefix>/opt/<name>`.
    pub opt: PathBuf,
    pub keg_only: bool,
    /// A runtime (not build-only) dependency: its `lib` goes into the rpath.
    pub runtime: bool,
}

/// What a build needs to know about the formula being built.
pub struct Target<'a> {
    pub name: &'a str,
    /// `Cellar/<name>/<version>`.
    pub keg: &'a Path,
    /// The unpacked source.
    pub buildpath: &'a Path,
    pub deps: &'a [Dep],
}

/// Names the wrapper directory links to ferment (brew's `shims/*/super/bin`).
const WRAPPERS: &[&str] = &[
    "cc",
    "c89",
    "c99",
    "c++",
    "cpp",
    "clang",
    "clang++",
    "gcc",
    "g++",
    "ld",
    "ld.gold",
    "gold",
    "rustc_wrapper",
];

/// Create (or refresh) `<prefix>/var/ferment/shims/super`, whose compiler
/// names are links to this ferment executable.
pub fn shims_dir(config: &Config) -> Result<PathBuf> {
    let dir = config.paths.prefix.join("var/ferment/shims/super");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let exe = std::env::current_exe().context("find the ferment executable")?;
    let versioned = (8..=16).flat_map(|n| [format!("gcc-{n}"), format!("g++-{n}")]);
    for name in WRAPPERS
        .iter()
        .map(|name| (*name).to_owned())
        .chain(versioned)
    {
        let link = dir.join(&name);
        if std::fs::read_link(&link).ok().as_deref() == Some(exe.as_path()) {
            continue;
        }
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&exe, &link)
            .with_context(|| format!("create {}", link.display()))?;
    }
    Ok(dir)
}

/// Variables brew's `bin/brew` keeps from the caller's environment; a build
/// starts from these, as brew's environment filtering does.
const KEPT: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LANGUAGE",
    "http_proxy",
    "https_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ftp_proxy",
    "FTP_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];

fn join(paths: impl IntoIterator<Item = PathBuf>, only_existing: bool) -> Option<String> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for path in paths {
        if (!only_existing || path.exists()) && !seen.contains(&path) {
            seen.push(path);
        }
    }
    (!seen.is_empty()).then(|| {
        seen.iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// `make -j` jobs: `HOMEBREW_MAKE_JOBS`, else the number of CPUs.
fn make_jobs() -> usize {
    std::env::var("HOMEBREW_MAKE_JOBS")
        .ok()
        .and_then(|jobs| jobs.parse().ok())
        .filter(|jobs| *jobs > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// The complete environment of a build: everything else is cleared.
/// brew's `clear_sensitive_environment!`: variables that may hold
/// credentials never reach code from a tap.
pub fn sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "cookie",
        "key",
        "token",
        "password",
        "passphrase",
        "auth",
        "secret",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// The process environment without [`sensitive`] variables, for tap code
/// that runs outside a build (post_install, caveats, cask flight blocks).
pub fn tap_environment() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(key, _)| !sensitive(key))
        .collect()
}

pub fn build_environment(
    config: &Config,
    target: &Target<'_>,
    shims: &Path,
) -> Result<Vec<(String, String)>> {
    let paths = &config.paths;
    let prefix = &paths.prefix;
    let mac = config.platform.is_macos();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| KEPT.contains(&key.as_str()) || key.starts_with("HOMEBREW_"))
        .filter(|(key, _)| !sensitive(key) && key != "HOMEBREW_PATH")
        .collect();
    // git in a build (git sources, Go and Cargo git dependencies) verifies
    // TLS with the certificates the OS trusts, as ferment's own git does.
    if let Some(file) = crate::http::git_ca_file(paths) {
        env.push((
            "GIT_SSL_CAINFO".to_owned(),
            file.to_string_lossy().into_owned(),
        ));
    }
    let mut set = |key: &str, value: String| {
        env.retain(|(k, _)| k != key);
        env.push((key.to_owned(), value));
    };
    let s = |path: &Path| path.to_string_lossy().into_owned();

    // Staging: a private home and brew's package-manager caches.
    let home = target.buildpath.join(".brew_home");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(".gitignore"), "*")?;
    std::fs::write(
        home.join(".bazelrc"),
        format!("startup --output_user_root={}/_bazel\n", home.display()),
    )?;
    let temp = s(&paths.temp);
    let cache = &paths.cache;
    let java_cache = cache.join("java_cache");
    for (key, dir) in [
        ("BUNDLE_USER_CACHE", "bundler_cache"),
        ("CABAL_DIR", "cabal_cache"),
        ("CARGO_HOME", "cargo_cache"),
        ("COMPOSER_CACHE_DIR", "composer_cache"),
        ("GEM_SPEC_CACHE", "gem_cache"),
        ("GOCACHE", "go_cache"),
        ("GOPATH", "go_mod_cache"),
        ("HEX_HOME", "hex_cache"),
        ("NPM_CONFIG_CACHE", "npm_cache"),
        ("NPM_CONFIG_STORE_DIR", "pnpm_cache"),
        ("NUGET_PACKAGES", "nuget_cache"),
        ("PIP_CACHE_DIR", "pip_cache"),
        ("UV_CACHE_DIR", "uv_cache"),
        ("YARN_CACHE_FOLDER", "yarn_cache"),
        ("ZIG_GLOBAL_CACHE_DIR", "zig_cache"),
    ] {
        set(key, s(&cache.join(dir)));
    }
    set("BUNDLE_GLOBAL_GEM_CACHE", "true".into());
    set(
        "_JAVA_OPTIONS",
        format!(
            "-Duser.home={} -Djava.io.tmpdir={temp}",
            java_cache.display()
        ),
    );
    set("HOME", s(&home));
    for key in ["TMPDIR", "TEMP", "TMP"] {
        set(key, temp.clone());
    }
    set("GIT_CONFIG_GLOBAL", "/dev/null".into());
    set("GIT_TERMINAL_PROMPT", "0".into());
    set("GOENV", "off".into());
    set("PIP_CONFIG_FILE", "/dev/null".into());
    set("NPM_CONFIG_USERCONFIG", "/dev/null".into());
    set(
        "CURL_HOME",
        std::env::var("CURL_HOME").unwrap_or_else(|_| s(&home)),
    );
    set("PYTHONDONTWRITEBYTECODE", "1".into());
    set("XDG_CONFIG_HOME", format!("{}/.config", home.display()));

    // Superenv.
    let deps = target.deps;
    let keg_only: Vec<&Dep> = deps.iter().filter(|dep| dep.keg_only).collect();
    let (cc, cxx) = if mac {
        ("clang", "clang++")
    } else {
        ("gcc", "g++")
    };
    set("CC", cc.into());
    set("OBJC", cc.into());
    set("CXX", cxx.into());
    set("OBJCXX", cxx.into());
    set("HOMEBREW_CC", cc.into());
    set("HOMEBREW_ENV", "super".into());
    let jobs = make_jobs();
    set("MAKEFLAGS", format!("-j{jobs}"));
    set("HOMEBREW_MAKE_JOBS", jobs.to_string());
    set("RUSTC_WRAPPER", s(&shims.join("rustc_wrapper")));
    set("HOMEBREW_RUSTFLAGS", "--codegen target-cpu=native".into());
    // Python formulae put their unversioned `python3` links on PATH.
    let python_bins = deps
        .iter()
        .filter(|dep| dep.name == "python" || dep.name.starts_with("python@"))
        .map(|dep| dep.opt.join("libexec/bin"));
    let linux_extra = (!mac)
        .then(|| ["binutils", "make"].map(|name| prefix.join("opt").join(name).join("bin")))
        .into_iter()
        .flatten();
    let path = join(
        std::iter::once(shims.to_path_buf())
            .chain(deps.iter().map(|dep| dep.opt.join("bin")))
            .chain(python_bins)
            .chain(linux_extra)
            .chain(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from)),
        true,
    );
    set("PATH", path.unwrap_or_default());
    if let Some(pkg) = join(
        deps.iter()
            .map(|dep| dep.opt.join("lib/pkgconfig"))
            .chain(deps.iter().map(|dep| dep.opt.join("share/pkgconfig"))),
        true,
    ) {
        set("PKG_CONFIG_PATH", pkg);
    }
    let pkg_libdir = if mac {
        join([PathBuf::from("/usr/lib/pkgconfig")], true)
    } else {
        None
    };
    set("PKG_CONFIG_LIBDIR", pkg_libdir.unwrap_or_default());
    set("HOMEBREW_CCCFG", String::new());
    set(
        "HOMEBREW_OPTIMIZATION_LEVEL",
        if mac { "Os" } else { "O2" }.into(),
    );
    // brew points HOMEBREW_RUBY_PATH at its Ruby; some install scripts run
    // `${HOMEBREW_RUBY_PATH} -pi -e ...`. fm has no Ruby of its own: use the
    // ruby formula if installed, else the system's.
    if let Some(ruby) = [
        prefix.join("opt/ruby/bin/ruby"),
        PathBuf::from("/usr/bin/ruby"),
        PathBuf::from("/usr/local/bin/ruby"),
    ]
    .into_iter()
    .find(|ruby| ruby.is_file())
    {
        set("HOMEBREW_RUBY_PATH", s(&ruby));
    }
    let ferment = std::env::current_exe()
        .map(|exe| s(&exe))
        .unwrap_or_default();
    set("HOMEBREW_BREW_FILE", ferment);
    set("HOMEBREW_PREFIX", s(prefix));
    set("HOMEBREW_CELLAR", s(&paths.cellar));
    set("HOMEBREW_OPT", s(&prefix.join("opt")));
    set("HOMEBREW_TEMP", temp.clone());
    set("HOMEBREW_CACHE", s(cache));
    // brew's optimization flags for a local build: the native CPU on Linux;
    // on macOS the oldest CPU of the platform (none on Apple silicon,
    // westmere for Intel on Ventura and later, else nehalem).
    let optflags = match (mac, config.platform.arch, config.platform.macos_version) {
        (false, _, _) => "-march=native",
        (true, crate::config::Arch::Arm64, _) => "",
        (true, _, Some((major, _))) if major >= 13 => "-march=westmere",
        (true, _, _) => "-march=nehalem",
    };
    set("HOMEBREW_OPTFLAGS", optflags.into());
    if let Some(cmake) = join(
        keg_only
            .iter()
            .map(|dep| dep.opt.clone())
            .chain([prefix.clone()]),
        true,
    ) {
        set("CMAKE_PREFIX_PATH", cmake);
    }
    if let Some(frameworks) = join(deps.iter().map(|dep| dep.opt.join("Frameworks")), true) {
        set("CMAKE_FRAMEWORK_PATH", frameworks);
    }
    if let Some(aclocal) = join(
        keg_only
            .iter()
            .map(|dep| dep.opt.join("share/aclocal"))
            .chain([prefix.join("share/aclocal")]),
        true,
    ) {
        set("ACLOCAL_PATH", aclocal);
    }
    let m4_users: &[&str] = if mac {
        &["libtool"]
    } else {
        &["libtool", "bison"]
    };
    if deps.iter().any(|dep| m4_users.contains(&dep.name.as_str())) {
        set("M4", format!("{}/opt/m4/bin/m4", prefix.display()));
    }
    if let Some(isystem) = join([prefix.join("include")], true) {
        set("HOMEBREW_ISYSTEM_PATHS", isystem);
    }
    if let Some(include) = join(keg_only.iter().map(|dep| dep.opt.join("include")), true) {
        set("HOMEBREW_INCLUDE_PATHS", include);
    }
    if let Some(libraries) = join(
        keg_only
            .iter()
            .filter(|dep| dep.name != "llvm" && !dep.name.starts_with("llvm@"))
            .map(|dep| dep.opt.join("lib"))
            .chain([prefix.join("lib")]),
        true,
    ) {
        set("HOMEBREW_LIBRARY_PATHS", libraries);
    }
    set(
        "HOMEBREW_DEPENDENCIES",
        deps.iter()
            .map(|dep| dep.name.as_str())
            .collect::<Vec<_>>()
            .join(","),
    );
    set("HOMEBREW_FORMULA_PREFIX", s(target.keg));
    set("HOMEBREW_FORMULA_BUILDPATH", s(target.buildpath));
    for (key, value) in [
        ("OPENSSL_NO_VENDOR", "1"),
        ("GOTOOLCHAIN", "local"),
        ("MATURIN_NO_INSTALL_RUST", "1"),
        ("HIDAPI_SYSTEM_HIDAPI", "1"),
        ("PYZMQ_NO_BUNDLE", "1"),
        ("SODIUM_INSTALL", "system"),
        ("BUNDLE_FORCE_RUBY_PLATFORM", "true"),
        ("BUNDLE_VERSION", "system"),
        ("BUNDLE_WITHOUT", "development:test"),
        ("OPAMNODEPEXTS", "1"),
        ("OPAMYES", "1"),
    ] {
        set(key, value.into());
    }
    if mac {
        let sdk = std::process::Command::new("/usr/bin/xcrun")
            .args(["--show-sdk-path"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .filter(|path| !path.is_empty());
        if let Some(sdk) = sdk {
            set("HOMEBREW_SDKROOT", sdk);
        }
        if let Some((major, _)) = config.platform.macos_version {
            set("HOMEBREW_MACOSX_DEPLOYMENT_TARGET", major.to_string());
            if major >= 14 {
                set("am_cv_func_iconv_works", "yes".into());
            }
        }
        set("HOMEBREW_PREFER_CLT_PROXIES", "1".into());
        set("ZERO_AR_DATE", "1".into());
    } else {
        let loader = prefix.join("lib/ld.so");
        if loader.exists() {
            set("HOMEBREW_DYNAMIC_LINKER", s(&loader));
        }
        let rpath = std::iter::once(target.keg.join("lib"))
            .chain([prefix.join("opt/gcc/lib/gcc/current")])
            .chain(
                deps.iter()
                    .filter(|dep| dep.runtime)
                    .map(|dep| dep.opt.join("lib"))
                    .filter(|lib| lib.exists()),
            )
            .chain([prefix.join("lib")]);
        set(
            "HOMEBREW_RPATH_PATHS",
            join(rpath, false).unwrap_or_default(),
        );
        if config.platform.arch == crate::config::Arch::Arm64 {
            set("JEMALLOC_SYS_WITH_LG_PAGE", "16".into());
        }
    }
    Ok(env)
}

/// Run as brew's `shims/shared/rustc_wrapper`: append `HOMEBREW_RUSTFLAGS`
/// to the rustc command cargo passes, and never return.
pub fn rustc_wrapper(argv: Vec<String>) -> ! {
    use std::os::unix::process::CommandExt as _;
    let mut args = argv.into_iter();
    let Some(rustc) = args.next() else {
        eprintln!("rustc_wrapper: cargo passes rustc as the first argument; got nothing");
        std::process::exit(2);
    };
    let flags = std::env::var("HOMEBREW_RUSTFLAGS").unwrap_or_default();
    let error = std::process::Command::new(&rustc)
        .args(args)
        .args(flags.split_whitespace())
        .exec();
    eprintln!("rustc_wrapper: could not run {rustc}: {error}");
    std::process::exit(127)
}

#[cfg(test)]
mod tests {
    #[test]
    fn credentials_never_reach_tap_code() {
        for key in [
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "HOMEBREW_GPG_PASSPHRASE",
            "npm_config__auth",
            "Cookie_Jar",
        ] {
            assert!(super::sensitive(key), "{key}");
        }
        for key in ["PATH", "HOME", "LANG", "HOMEBREW_PREFIX"] {
            assert!(!super::sensitive(key), "{key}");
        }
    }
}
