//! Homebrew's formula-specific post-install actions, ported from
//! `Library/Homebrew/install_steps/formula_actions.rb`.
//!
//! `post_install` runs the generic step types. These six are bespoke Ruby
//! methods in brew: `configure_gcc_runtime` (gcc, gcc@N),
//! `configure_glibc_runtime` (glibc, glibc@N), `configure_clang_system`
//! (llvm@N), `configure_php` (php, php@8.x), `bootstrap_cpython`
//! (python@3.9-3.11) and `bootstrap_pypy` (pypy3.x). Each port writes the same
//! files, makes the same links and runs the same commands with the same
//! arguments, in the same order. A command that is missing or fails is an
//! error, as it is with brew's `system_command!`.

use crate::config::{Config, Os};
use crate::version::Version;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde_json::Value;
use std::ffi::OsStr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What an action knows about the formula it runs for.
pub(crate) struct ActionContext<'a> {
    pub config: &'a Config,
    /// The versioned keg, `Cellar/<name>/<pkg_version>`. During
    /// post-install this is what brew's `formula.prefix` returns.
    pub keg: &'a Path,
    pub name: &'a str,
    /// The formula version without `_revision`, such as `3.11.9`.
    pub version: &'a str,
}

impl ActionContext<'_> {
    /// `HOMEBREW_PREFIX`.
    fn prefix(&self) -> &Path {
        &self.config.paths.prefix
    }

    /// `HOMEBREW_PREFIX/opt/<formula>`.
    fn opt(&self, formula: &str) -> PathBuf {
        self.config.paths.opt().join(formula)
    }

    /// The formula version, which brew requires for `action`.
    fn version(&self, action: &str) -> Result<Version> {
        ensure!(
            !self.version.is_empty(),
            "the `{action}` post-install step of {} needs the formula version, but the API record has no `stable_version`. Run `fm update` to refresh the formula data, then `fm postinstall {}`",
            self.name,
            self.name
        );
        Ok(Version::new(self.version))
    }
}

/// Run the bespoke action `kind`. Returns `false` when `kind` is not one of
/// the actions this module knows.
pub(crate) fn run(kind: &str, step: &Value, ctx: &ActionContext) -> Result<bool> {
    match kind {
        "configure_gcc_runtime" => configure_gcc_runtime(ctx)?,
        "configure_glibc_runtime" => configure_glibc_runtime(
            ctx,
            std::env::vars_os().filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            }),
        )?,
        "configure_clang_system" => configure_clang_system(ctx)?,
        "configure_php" => configure_php(ctx)?,
        "bootstrap_cpython" => bootstrap_cpython(ctx)?,
        "bootstrap_pypy" => {
            let abi = step
                .get("abi_version")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow!(
                        "the `bootstrap_pypy` post-install step of {} has no `abi_version` string (got {step}). It must name the Python ABI, such as \"3.10\". Run `fm update` to refresh the formula data",
                        ctx.name
                    )
                })?;
            bootstrap_pypy(ctx, abi)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Run `command` as brew's `system_command!` does: standard error goes to
/// the terminal and a non-zero exit is an error. With `capture`, standard
/// output is returned; otherwise it is printed.
fn system(command: &mut Command, capture: bool) -> Result<String> {
    let shown = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let output = command
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| {
            format!(
                "could not start `{shown}`. The program must exist and be executable; reinstall the formula that provides it"
            )
        })?;
    ensure!(
        output.status.success(),
        "`{shown}` failed ({}). This command must succeed; fix the error it printed above",
        output.status
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Brew's `Pathname#install_symlink`: create `dir`, then replace
/// `dir/<name>` with a link to `source`. The link is relative from the real
/// path of `dir` to the real path of `source`'s parent; a relative `source`
/// is taken from `dir`.
fn install_symlink(dir: &Path, source: &Path, name: impl AsRef<OsStr>) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let real_dir = dir
        .canonicalize()
        .with_context(|| format!("resolve {}", dir.display()))?;
    let source = real_dir.join(source);
    let source = match (source.parent(), source.file_name()) {
        (Some(parent), Some(base)) if parent.exists() => parent.canonicalize()?.join(base),
        _ => source,
    };
    let target = crate::link::relative_path(&real_dir, &source);
    // `FileUtils.ln_sf` puts the link inside an existing directory.
    let mut link = real_dir.join(name.as_ref());
    if link.is_dir() {
        link.push(target.file_name().unwrap_or_default());
    }
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&target, &link)
        .with_context(|| format!("link {} -> {}", link.display(), target.display()))
}

/// Brew's `Pathname#atomic_write`: write a temporary file beside `path`,
/// give it the mode of the file it replaces (a new file keeps the default
/// mode), then rename it into place. The directory must exist.
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let temp = path.with_file_name(format!(
        ".{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = (|| {
        std::fs::write(&temp, content)?;
        if let Ok(old) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, old.permissions())?;
        }
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.with_context(|| format!("write {}", path.display()))
}

/// `FileUtils.rm_rf`: remove a file, link or directory tree; errors are
/// ignored, as brew ignores them.
fn remove_entry(path: &Path) {
    let _ = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => Ok(()),
    };
}

/// `run_configure_gcc_runtime`: on Linux, link the C runtime start files next
/// to libgcc and write a GCC specs file that points at Homebrew's prefix,
/// glibc and dynamic linker.
fn configure_gcc_runtime(ctx: &ActionContext) -> Result<()> {
    if ctx.config.platform.os != Os::Linux {
        return Ok(());
    }
    let major = ctx.version("configure_gcc_runtime")?.major();
    let prefix = ctx.prefix();
    let gcc = ctx.keg.join("bin").join(format!("gcc-{major}"));
    let libgcc_file = system(Command::new(&gcc).arg("-print-libgcc-file-name"), true)?;
    let libgcc = Path::new(libgcc_file.trim())
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();

    let glibc_installed =
        std::fs::read_dir(ctx.config.paths.cellar.join("glibc")).is_ok_and(|kegs| {
            kegs.flatten()
                .any(|keg| keg.path().is_dir() && keg.path().join("INSTALL_RECEIPT.json").is_file())
        });
    let glibc_lib = ctx.opt("glibc").join("lib");
    let crtdir = if glibc_installed {
        glibc_lib.clone()
    } else {
        // brew asks `/usr/bin/cc -print-file-name=crti.o`, but a system
        // without a compiler has no `cc`; look where the C library's
        // development files install crti.o instead. Without it, nothing is
        // linked, like brew's `Dir[]` of a directory with no start files.
        let arch = std::env::consts::ARCH;
        [
            format!("/usr/lib/{arch}-linux-gnu"),
            "/usr/lib64".to_owned(),
            "/usr/lib".to_owned(),
            format!("/lib/{arch}-linux-gnu"),
            "/lib64".to_owned(),
            "/lib".to_owned(),
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|dir| dir.join("crti.o").is_file())
        .unwrap_or_default()
    };
    // `FileUtils.ln_sf Dir[crtdir/"*crt?.o"], libgcc`.
    for entry in std::fs::read_dir(&crtdir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let mut stem = text.strip_suffix(".o").unwrap_or("").chars();
        if text.starts_with('.') || stem.next_back().is_none() || !stem.as_str().ends_with("crt") {
            continue;
        }
        let link = libgcc.join(&name);
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(crtdir.join(&name), &link)
            .with_context(|| format!("link {} into {}", text, libgcc.display()))?;
    }

    let specs = libgcc.join("specs");
    let specs_orig = libgcc.join("specs.orig");
    crate::ui::ohai(&format!("Creating the GCC specs file: {}", specs.display()));
    let _ = std::fs::remove_file(&specs_orig);
    let _ = std::fs::remove_file(&specs);
    let mut header_dirs = vec![prefix.join("include")];
    if glibc_installed {
        header_dirs.push(ctx.opt("glibc").join("include"));
    } else {
        let target = system(Command::new(&gcc).arg("-print-multiarch"), true)?;
        header_dirs.push(PathBuf::from(format!("/usr/include/{}", target.trim())));
        header_dirs.push(PathBuf::from("/usr/include"));
    }

    let mut specs_text = system(Command::new(&gcc).arg("-dumpspecs"), true)?;
    std::fs::write(&specs_orig, &specs_text)
        .with_context(|| format!("write {}", specs_orig.display()))?;
    let libdir = if ctx.name == "gcc" {
        prefix.join("lib/gcc/current")
    } else {
        prefix.join("lib/gcc").join(&major)
    };
    let link_libgcc = if glibc_installed {
        format!("-nostdlib -L{} -L{}", libgcc.display(), glibc_lib.display())
    } else {
        "+".to_owned()
    };
    // Ruby's `to_i` reads a non-number as 0.
    let homebrew_rpath = major.parse::<u64>().unwrap_or(0) >= 11;
    let include_flags = header_dirs
        .iter()
        .map(|dir| format!("-idirafter {}", dir.display()))
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = prefix.display();
    let libdir = libdir.display();
    let rpath_flag = if homebrew_rpath {
        String::new()
    } else {
        format!(" -rpath {prefix}/lib")
    };
    // GCC rejects a specs file with two blank lines in a row as malformed.
    let rpath_spec = if homebrew_rpath {
        format!("\n*homebrew_rpath:\n-rpath {prefix}/lib\n")
    } else {
        String::new()
    };
    specs_text.push_str(&format!(
        "*cpp_unique_options:\n\
         + -isysroot {prefix}/nonexistent {include_flags}\n\
         \n\
         *link_libgcc:\n\
         {link_libgcc} -L{libdir} -L{prefix}/lib\n\
         \n\
         *link:\n\
         + --dynamic-linker {prefix}/lib/ld.so -rpath {libdir}{rpath_flag}\n\
         {rpath_spec}\n"
    ));
    if homebrew_rpath {
        specs_text = specs_text.replace(" %o ", " %o %(homebrew_rpath) ");
    }
    std::fs::write(&specs, specs_text).with_context(|| format!("write {}", specs.display()))
}

/// `run_configure_glibc_runtime`: compile locale data for the user's
/// locales plus `en_US.UTF-8`, and link the system time zone data. `env` is
/// the process environment.
fn configure_glibc_runtime(
    ctx: &ActionContext,
    env: impl Iterator<Item = (String, String)>,
) -> Result<()> {
    let locale_dir = ctx.keg.join("lib/locale");
    std::fs::create_dir_all(&locale_dir)
        .with_context(|| format!("create {}", locale_dir.display()))?;
    let legacy = ctx.name != "glibc";
    let mut locales: Vec<String> = env
        .filter(|(key, value)| {
            (key == "LANG" || key.starts_with("LC_") || (!legacy && key == "HOMEBREW_LANG"))
                && value != "C"
                && !(legacy && value.starts_with("C."))
        })
        .map(|(_, value)| value)
        .collect();
    locales.push("en_US.UTF-8".to_owned());
    locales.sort();
    locales.dedup();
    crate::ui::ohai(&format!("Installing locale data for {}", locales.join(" ")));
    let localedef = ctx.keg.join("bin/localedef");
    for locale in locales.iter().filter(|locale| !locale.is_empty()) {
        let mut parts = locale.splitn(2, '.');
        let mut command = Command::new(&localedef);
        command.arg("-i").arg(parts.next().unwrap_or_default());
        if let Some(charmap) = parts.next().filter(|charmap| !charmap.trim().is_empty()) {
            command
                .arg("-f")
                .arg(if charmap == "utf8" { "UTF-8" } else { charmap });
        }
        system(command.arg(locale), false)?;
    }

    for (source, target) in [
        (
            Path::new("/etc/localtime"),
            ctx.prefix().join("etc/localtime"),
        ),
        (
            Path::new("/usr/share/zoneinfo"),
            ctx.keg.join("share/zoneinfo"),
        ),
    ] {
        if source.exists() && !target.exists() {
            std::os::unix::fs::symlink(source, &target)
                .with_context(|| format!("link {} -> {}", target.display(), source.display()))?;
        }
    }
    Ok(())
}

/// `run_configure_clang_system`: on macOS, write the clang configuration
/// files that point each Apple target triple at the Command Line Tools SDK.
fn configure_clang_system(ctx: &ActionContext) -> Result<()> {
    let platform = &ctx.config.platform;
    if !platform.is_macos() {
        return Ok(());
    }
    let (major, minor) = platform.macos_version.ok_or_else(|| {
        anyhow!(
            "ferment could not read the macOS version from /System/Library/CoreServices/SystemVersion.plist, which the `configure_clang_system` step of {} needs. Check that the file exists and has a ProductVersion such as 15.1",
            ctx.name
        )
    })?;
    // `MacOS.version` drops everything after the major version from Big Sur on.
    let macos_version = if major >= 11 {
        major.to_string()
    } else {
        format!("{major}.{minor}")
    };
    let release = system(Command::new("uname").arg("-r"), true)?;
    let kernel_version = Version::new(release.trim()).major();
    ensure!(
        !kernel_version.is_empty(),
        "`uname -r` printed {release:?}, but the `configure_clang_system` step of {} needs a kernel release such as 24.1.0. Check the `uname` on your PATH",
        ctx.name
    );
    let mut arches = vec!["arm64", "x86_64", "aarch64"];
    if !arches.contains(&platform.arch_name()) {
        arches.push(platform.arch_name());
    }
    let systems = [
        format!("darwin{kernel_version}"),
        format!("macosx{macos_version}"),
    ];
    let config_dir = ctx.prefix().join("etc/clang");
    let config_file =
        |system: &str, arch: &str| config_dir.join(format!("{arch}-apple-{system}.cfg"));
    if arches.iter().all(|arch| {
        systems
            .iter()
            .all(|system| config_file(system, arch).exists())
    }) {
        return Ok(());
    }

    std::fs::create_dir_all(&config_dir)
        .with_context(|| format!("create {}", config_dir.display()))?;
    let content =
        format!("-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX{macos_version}.sdk\n");
    for system in &systems {
        for arch in &arches {
            atomic_write(&config_file(system, arch), &content)?;
        }
    }
    Ok(())
}

/// `FileUtils.cp_r "<source>/.", destination`: copy the contents of `source`
/// into `destination`. New files take the source mode; existing files are
/// overwritten in place; links are copied as links.
fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    if let Err(error) = std::fs::create_dir(destination)
        && !std::fs::symlink_metadata(destination).is_ok_and(|meta| meta.is_dir())
    {
        return Err(error).with_context(|| format!("create {}", destination.display()));
    }
    let entries =
        std::fs::read_dir(source).with_context(|| format!("read {}", source.display()))?;
    for entry in entries {
        let entry = entry?;
        let (from, to) = (entry.path(), destination.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&from)?, &to)
                .with_context(|| format!("copy the link {} to {}", from.display(), to.display()))?;
        } else {
            let mut input =
                std::fs::File::open(&from).with_context(|| format!("read {}", from.display()))?;
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(input.metadata()?.permissions().mode())
                .open(&to)
                .with_context(|| format!("write {}", to.display()))?;
            std::io::copy(&mut input, &mut output)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

/// `run_configure_php`: make the bundled PEAR state writable, share PECL and
/// PEAR directories through the prefix, point PEAR's configuration at them,
/// and enable OPcache when the build has it as an extension.
fn configure_php(ctx: &ActionContext) -> Result<()> {
    let prefix = ctx.prefix();
    let pear_prefix = ctx.keg.join("share").join(ctx.name).join("pear");
    let channels = [
        pear_prefix.join(".channels"),
        pear_prefix.join(".channels/.alias"),
    ];
    let channel_dirs: Vec<&PathBuf> = channels.iter().filter(|dir| dir.is_dir()).collect();
    for dir in &channel_dirs {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("make {} accessible", dir.display()))?;
    }
    let mut pear_files: Vec<PathBuf> = [".depdblock", ".filemap", ".depdb", ".lock"]
        .iter()
        .map(|file| pear_prefix.join(file))
        .filter(|path| path.is_file())
        .collect();
    for dir in &channel_dirs {
        for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let path = entry?.path();
            if path.is_file() {
                pear_files.push(path);
            }
        }
    }
    for file in &pear_files {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644))
            .with_context(|| format!("make {} writable", file.display()))?;
    }

    let pecl_path = prefix.join("lib/php/pecl");
    std::fs::create_dir_all(&pecl_path)
        .with_context(|| format!("create {}", pecl_path.display()))?;
    let prefix_pecl = ctx.keg.join("pecl");
    if std::fs::symlink_metadata(&prefix_pecl).is_ok_and(|meta| meta.file_type().is_symlink()) {
        std::fs::remove_file(&prefix_pecl)
            .with_context(|| format!("remove {}", prefix_pecl.display()))?;
    }
    if !prefix_pecl.exists() {
        std::os::unix::fs::symlink(&pecl_path, &prefix_pecl)
            .with_context(|| format!("link {}", prefix_pecl.display()))?;
    }
    let extension_dir = system(
        Command::new(ctx.keg.join("bin/php-config")).arg("--extension-dir"),
        true,
    )?;
    let php_basename = Path::new(extension_dir.trim())
        .file_name()
        .ok_or_else(|| {
            anyhow!(
                "`php-config --extension-dir` printed {extension_dir:?}, but the `configure_php` step of {} needs a directory such as .../lib/php/20240924. Reinstall with `fm reinstall {}`",
                ctx.name,
                ctx.name
            )
        })?
        .to_owned();
    let pecl_extensions = pecl_path.join(&php_basename);
    std::fs::create_dir_all(&pecl_extensions)
        .with_context(|| format!("create {}", pecl_extensions.display()))?;

    let major_minor = ctx.version("configure_php")?.major_minor();
    let pear_dir = if ctx.name == "php" {
        "pear".to_owned()
    } else {
        format!("pear@{major_minor}")
    };
    let pear_path = prefix.join("share").join(pear_dir);
    copy_tree(&pear_prefix, &pear_path)?;
    let opt_prefix = ctx.opt(ctx.name);
    let php_ext_dir = opt_prefix.join("lib/php").join(&php_basename);
    let etc_php = prefix.join("etc/php").join(&major_minor);
    let pear = ctx.keg.join("bin/pear");
    for (key, value) in [
        ("php_ini", etc_php.join("php.ini")),
        ("php_dir", pear_path.clone()),
        ("doc_dir", pear_path.join("doc")),
        ("ext_dir", pecl_extensions),
        ("bin_dir", opt_prefix.join("bin")),
        ("data_dir", pear_path.join("data")),
        ("cfg_dir", pear_path.join("cfg")),
        ("www_dir", pear_path.join("htdocs")),
        ("man_dir", prefix.join("share/man")),
        ("test_dir", pear_path.join("test")),
        ("php_bin", opt_prefix.join("bin/php")),
    ] {
        // brew's `/(?<!bin|man)_dir$/`.
        if key.ends_with("_dir") && !key.ends_with("bin_dir") && !key.ends_with("man_dir") {
            std::fs::create_dir_all(&value)
                .with_context(|| format!("create {}", value.display()))?;
        }
        system(
            Command::new(&pear)
                .arg("config-set")
                .arg(key)
                .arg(&value)
                .arg("system"),
            false,
        )?;
    }
    system(Command::new(&pear).arg("update-channels"), false)?;

    let conf_d = etc_php.join("conf.d");
    std::fs::create_dir_all(&conf_d).with_context(|| format!("create {}", conf_d.display()))?;
    // OPcache is part of the PHP binary as of PHP 8.5.
    let opcache = php_ext_dir.join("opcache.so");
    if !opcache.exists() {
        return Ok(());
    }
    let ext_config = conf_d.join("ext-opcache.ini");
    let line = format!("zend_extension=\"{}\"", opcache.display());
    if ext_config.exists() {
        let text = std::fs::read_to_string(&ext_config)
            .with_context(|| format!("read {}", ext_config.display()))?;
        let pattern = regex::Regex::new(r"(?m)^\s*zend_extension\s*=.*$")?;
        let found = pattern.is_match(&text);
        atomic_write(
            &ext_config,
            &pattern.replace_all(&text, regex::NoExpand(&line)),
        )?;
        ensure!(
            found,
            "{} has no `zend_extension=` line to point at {}. Add the line `{line}` to it, or delete the file and run `fm postinstall {}`",
            ext_config.display(),
            opcache.display(),
            ctx.name
        );
    } else {
        atomic_write(&ext_config, &format!("[opcache]\n{line}\n"))?;
    }
    Ok(())
}

/// `run_bootstrap_cpython`: share `site-packages` through the prefix, install
/// the bundled setuptools, pip and wheel into it, and link `pip`/`wheel`.
fn bootstrap_cpython(ctx: &ActionContext) -> Result<()> {
    let prefix = ctx.prefix();
    let major_minor = ctx.version("bootstrap_cpython")?.major_minor();
    let site_packages = prefix.join(format!("lib/python{major_minor}/site-packages"));
    let lib_cellar = if ctx.config.platform.is_macos() {
        ctx.keg.join(format!(
            "Frameworks/Python.framework/Versions/{major_minor}/lib/python{major_minor}"
        ))
    } else {
        ctx.keg.join(format!("lib/python{major_minor}"))
    };
    std::fs::create_dir_all(&site_packages)
        .with_context(|| format!("create {}", site_packages.display()))?;
    remove_entry(&lib_cellar.join("site-packages"));
    install_symlink(&lib_cellar, &site_packages, "site-packages")?;
    for entry in std::fs::read_dir(&site_packages)
        .with_context(|| format!("read {}", site_packages.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `sitecustomize.py[co]`, `<package>[-_.][0-9]*` and `<package>`.
        let stale = name == "sitecustomize.pyc"
            || name == "sitecustomize.pyo"
            || ["setuptools", "distribute", "pip", "wheel"]
                .iter()
                .any(|package| {
                    name.strip_prefix(package).is_some_and(|rest| {
                        let mut rest = rest.chars();
                        rest.as_str().is_empty()
                            || (matches!(rest.next(), Some('-' | '_' | '.'))
                                && rest.next().is_some_and(|c| c.is_ascii_digit()))
                    })
                });
        if stale {
            remove_entry(&entry.path());
        }
    }

    let python = ctx.keg.join(format!("bin/python{major_minor}"));
    system(
        Command::new(&python)
            .args(["-Im", "ensurepip"])
            .env_remove("PYTHONPATH"),
        false,
    )?;
    let bundled = lib_cellar.join("ensurepip/_bundled");
    let libexec = ctx.keg.join("libexec");
    let mut wheels = Vec::new();
    for (dir, package) in [
        (&bundled, "setuptools"),
        (&bundled, "pip"),
        (&libexec, "wheel"),
    ] {
        let (head, tail) = (format!("{package}-"), "-py3-none-any.whl");
        let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.len() >= head.len() + tail.len()
                    && name.starts_with(&head)
                    && name.ends_with(tail)
            })
            .map(|entry| entry.path())
            .collect();
        ensure!(
            matches.len() == 1,
            "CPython bootstrap wheel must match exactly one path: {}/{head}*{tail} matched {}. Reinstall with `fm reinstall {}` to restore the bundled wheels",
            dir.display(),
            matches.len(),
            ctx.name
        );
        wheels.push(matches.remove(0));
    }
    system(
        Command::new(&python)
            .args([
                "-Im",
                "pip",
                "install",
                "-v",
                "--no-deps",
                "--no-index",
                "--upgrade",
                "--isolated",
            ])
            .arg(format!("--target={}", site_packages.display()))
            .args(&wheels)
            .env_remove("PYTHONPATH"),
        false,
    )?;

    let bin = ctx.keg.join("bin");
    let staged_bin = site_packages.join("bin");
    for entry in
        std::fs::read_dir(&staged_bin).with_context(|| format!("read {}", staged_bin.display()))?
    {
        let entry = entry?;
        let destination = bin.join(entry.file_name());
        ensure!(
            !destination.is_dir(),
            "cannot move {} into {}: a directory with that name is in the way. Remove it, then run `fm postinstall {}`",
            entry.path().display(),
            bin.display(),
            ctx.name
        );
        std::fs::rename(entry.path(), &destination)
            .with_context(|| format!("move {} into {}", entry.path().display(), bin.display()))?;
    }
    std::fs::remove_dir(&staged_bin).with_context(|| format!("remove {}", staged_bin.display()))?;
    remove_entry(&bin.join("pip"));
    remove_entry(&bin.join("pip3"));
    let (pip, wheel) = (format!("pip{major_minor}"), format!("wheel{major_minor}"));
    std::fs::rename(bin.join("wheel"), bin.join(&wheel))
        .with_context(|| format!("rename {} to {wheel}", bin.join("wheel").display()))?;
    for (short_name, long_name) in [
        ("pip", &pip),
        ("pip3", &pip),
        ("wheel", &wheel),
        ("wheel3", &wheel),
    ] {
        let source = bin
            .join(long_name)
            .canonicalize()
            .with_context(|| format!("resolve {}", bin.join(long_name).display()))?;
        install_symlink(&libexec.join("bin"), &source, short_name)?;
    }
    for long_name in [&wheel, &pip] {
        install_symlink(&prefix.join("bin"), &bin.join(long_name), long_name)?;
    }

    // `make_cpython_venv_activation_scripts_writable`: `chmod u+w` every file
    // under `venv/scripts/**/*` (no hidden entries, no linked directories).
    let mut dirs = vec![lib_cellar.join("venv/scripts")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs.push(path.clone());
            }
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.is_file()
            {
                std::fs::set_permissions(
                    &path,
                    std::fs::Permissions::from_mode(meta.permissions().mode() | 0o200),
                )
                .with_context(|| format!("make {} writable", path.display()))?;
            }
        }
    }
    if major_minor != "3.9" {
        return Ok(());
    }

    let join = |dirs: [PathBuf; 3]| {
        dirs.iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(":")
    };
    let include_dirs = join([
        prefix.join("include"),
        ctx.opt("openssl@3").join("include"),
        ctx.opt("sqlite").join("include"),
    ]);
    let library_dirs = join([
        prefix.join("lib"),
        ctx.opt("openssl@3").join("lib"),
        ctx.opt("sqlite").join("lib"),
    ]);
    atomic_write(
        &lib_cellar.join("distutils/distutils.cfg"),
        &format!(
            "[install]\nprefix={}\n[build_ext]\ninclude_dirs={include_dirs}\nlibrary_dirs={library_dirs}\n",
            prefix.display()
        ),
    )?;
    let framework_compat = site_packages.join("setuptools/_distutils/command/_framework_compat.py");
    let text = std::fs::read_to_string(&framework_compat)
        .with_context(|| format!("read {}", framework_compat.display()))?;
    let pattern = regex::Regex::new(r"(?m)^(\s+homebrew_prefix\s+=\s+).*")?;
    let found = pattern.is_match(&text);
    let replaced = pattern.replace_all(&text, |captures: &regex::Captures| {
        format!("{}'{}'", &captures[1], prefix.display())
    });
    atomic_write(&framework_compat, &replaced)?;
    ensure!(
        found,
        "{} has no indented `homebrew_prefix = ...` line, so setuptools cannot be pointed at {}. Reinstall with `fm reinstall {}`",
        framework_compat.display(),
        prefix.display(),
        ctx.name
    );
    Ok(())
}

/// `run_bootstrap_pypy`: share `site-packages` and a scripts folder through
/// the prefix, install the bundled setuptools and pip, and link `pip_pypy`.
fn bootstrap_pypy(ctx: &ActionContext, abi: &str) -> Result<()> {
    let prefix = ctx.prefix();
    let pypy = ctx.keg.join(format!("bin/pypy{abi}"));
    // brew runs these imports for their side effects and ignores the result.
    for module in ["_sqlite3", "_curses", "syslog", "gdbm", "_tkinter"] {
        Command::new(&pypy)
            .arg("-c")
            .arg(format!("import {module}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| {
                format!(
                    "could not start {}. Reinstall with `fm reinstall {}`",
                    pypy.display(),
                    ctx.name
                )
            })?;
    }
    let site_packages = prefix.join(format!("lib/pypy{abi}/site-packages"));
    let libexec = ctx.keg.join("libexec");
    let lib_pypy = libexec.join(format!("lib/pypy{abi}"));
    let scripts_folder = prefix.join(format!("share/pypy{abi}"));
    std::fs::create_dir_all(&site_packages)
        .with_context(|| format!("create {}", site_packages.display()))?;
    let keepme = site_packages.join(".keepme");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&keepme)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()))
        .with_context(|| format!("touch {}", keepme.display()))?;
    remove_entry(&lib_pypy.join("site-packages"));
    install_symlink(&lib_pypy, &site_packages, "site-packages")?;
    if abi == "3.9" {
        if std::fs::symlink_metadata(&scripts_folder)
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            std::fs::remove_file(&scripts_folder)
                .with_context(|| format!("remove {}", scripts_folder.display()))?;
            let pkgshare = ctx.keg.join("share").join(ctx.name);
            for entry in std::fs::read_dir(&pkgshare)
                .with_context(|| format!("read {}", pkgshare.display()))?
            {
                let entry = entry?;
                install_symlink(&scripts_folder, &entry.path(), entry.file_name())?;
            }
        }
        if !libexec.join("bin").exists() {
            install_symlink(&libexec, &scripts_folder, "bin")?;
        }
    }
    std::fs::create_dir_all(&scripts_folder)
        .with_context(|| format!("create {}", scripts_folder.display()))?;
    atomic_write(
        &lib_pypy.join("distutils/distutils.cfg"),
        &format!("[install]\ninstall-scripts={}\n", scripts_folder.display()),
    )?;

    for package in ["setuptools", "pip"] {
        let archive = libexec.join(format!("post-install-resources/{package}.tar.gz"));
        if !archive.is_file() {
            bail!(
                "PyPy bootstrap archive is missing: {}. The {} bottle ships it; reinstall with `fm reinstall {}`",
                archive.display(),
                ctx.name,
                ctx.name
            );
        }
        let temp = tempfile::Builder::new()
            .prefix(&format!("homebrew-pypy-{package}"))
            .tempdir_in(&ctx.config.paths.temp)
            .with_context(|| {
                format!(
                    "create a temporary directory in {}. Set HOMEBREW_TEMP to a writable directory",
                    ctx.config.paths.temp.display()
                )
            })?;
        if cfg!(target_os = "macos") {
            system(
                Command::new("tar")
                    .args(["--extract", "--no-same-owner", "--file"])
                    .arg(&archive)
                    .arg("--directory")
                    .arg(temp.path())
                    .env("LC_ALL", "en_US.UTF-8"),
                false,
            )?;
        } else {
            // Linux need not have the xz or bzip2 programs tar runs.
            crate::unpack::extract_tar(&archive, temp.path())?;
        }
        let children: Vec<PathBuf> = std::fs::read_dir(temp.path())?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<_>>()?;
        let source = match children.as_slice() {
            [only] if only.is_dir() => only.clone(),
            _ => temp.path().to_path_buf(),
        };
        system(
            Command::new(&pypy)
                .args([
                    "-s",
                    "setup.py",
                    "--no-user-cfg",
                    "install",
                    "--force",
                    "--verbose",
                ])
                .current_dir(&source),
            false,
        )?;
    }

    let bin = ctx.keg.join("bin");
    let pip_pypy = format!("pip_pypy{abi}");
    install_symlink(&bin, &scripts_folder.join(format!("pip{abi}")), &pip_pypy)?;
    let mut prefix_links = vec![bin.join(&pip_pypy)];
    if ctx.name == "pypy3" {
        install_symlink(&bin, Path::new(&pip_pypy), "pip_pypy3")?;
        prefix_links.push(bin.join("pip_pypy3"));
    }
    for link in prefix_links {
        install_symlink(
            &prefix.join("bin"),
            &link,
            link.file_name().unwrap_or_default(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Arch, Platform};
    use std::fs::{self, Permissions};

    /// A scratch prefix holding the keg `Cellar/<name>/<version>/bin`. The
    /// root is canonical so link targets compare as plain paths.
    fn fixture(name: &str, version: &str) -> (tempfile::TempDir, Config, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut config = Config::from_env();
        config.paths.prefix = root.clone();
        config.paths.cellar = root.join("Cellar");
        config.paths.temp = root.join("tmp");
        let keg = config.paths.cellar.join(name).join(version);
        fs::create_dir_all(keg.join("bin")).unwrap();
        fs::create_dir_all(&config.paths.temp).unwrap();
        (dir, config, keg)
    }

    fn script(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn unknown_kinds_are_left_to_the_caller() {
        let (_dir, config, keg) = fixture("x", "1.0");
        let ctx = ActionContext {
            config: &config,
            keg: &keg,
            name: "x",
            version: "1.0",
        };
        assert!(!run("mkdir_p", &Value::Null, &ctx).unwrap());
    }

    #[test]
    fn gcc_links_crt_files_and_writes_specs_on_linux() {
        for (name, version, major) in [("gcc", "16.2.0", "16"), ("gcc@10", "10.5.0", "10")] {
            let (_dir, mut config, keg) = fixture(name, version);
            // macOS: nothing to do, and the missing compiler is never run.
            config.platform.os = Os::Macos;
            let ctx = ActionContext {
                config: &config,
                keg: &keg,
                name,
                version,
            };
            assert!(run("configure_gcc_runtime", &Value::Null, &ctx).unwrap());

            config.platform.os = Os::Linux;
            let p = config.paths.prefix.clone();
            let libgcc = keg.join(format!("lib/gcc/current/gcc/x86_64-pc-linux-gnu/{major}"));
            fs::create_dir_all(&libgcc).unwrap();
            fs::write(libgcc.join("specs"), "stale").unwrap();
            script(
                &keg.join(format!("bin/gcc-{major}")),
                &format!(
                    "case \"$1\" in\n-print-libgcc-file-name) echo '{}/libgcc.a' ;;\n-dumpspecs) printf '*link:\\nfoo %%o bar %%o baz\\n\\n' ;;\n*) exit 1 ;;\nesac\n",
                    libgcc.display()
                ),
            );
            let glibc_keg = config.paths.cellar.join("glibc/2.39");
            fs::create_dir_all(&glibc_keg).unwrap();
            fs::write(glibc_keg.join("INSTALL_RECEIPT.json"), "{}").unwrap();
            let glibc_lib = p.join("opt/glibc/lib");
            fs::create_dir_all(&glibc_lib).unwrap();
            for file in [
                "crt1.o",
                "crti.o",
                "crtn.o",
                "Scrt1.o",
                "crtbegin.o",
                "libc.so",
            ] {
                fs::write(glibc_lib.join(file), "").unwrap();
            }
            let ctx = ActionContext {
                config: &config,
                keg: &keg,
                name,
                version,
            };
            assert!(run("configure_gcc_runtime", &Value::Null, &ctx).unwrap());

            for file in ["crt1.o", "crti.o", "crtn.o", "Scrt1.o"] {
                assert_eq!(
                    fs::read_link(libgcc.join(file)).unwrap(),
                    glibc_lib.join(file)
                );
            }
            for file in ["crtbegin.o", "libc.so"] {
                assert!(fs::symlink_metadata(libgcc.join(file)).is_err());
            }
            assert_eq!(
                fs::read_to_string(libgcc.join("specs.orig")).unwrap(),
                "*link:\nfoo %o bar %o baz\n\n"
            );
            // Output of brew's Ruby heredoc for the same inputs.
            let (p, l) = (p.display(), libgcc.display());
            let expected = if major == "16" {
                format!(
                    "*link:\nfoo %o %(homebrew_rpath) bar %o %(homebrew_rpath) baz\n\n*cpp_unique_options:\n+ -isysroot {p}/nonexistent -idirafter {p}/include -idirafter {p}/opt/glibc/include\n\n*link_libgcc:\n-nostdlib -L{l} -L{p}/opt/glibc/lib -L{p}/lib/gcc/current -L{p}/lib\n\n*link:\n+ --dynamic-linker {p}/lib/ld.so -rpath {p}/lib/gcc/current\n\n*homebrew_rpath:\n-rpath {p}/lib\n\n"
                )
            } else {
                format!(
                    "*link:\nfoo %o bar %o baz\n\n*cpp_unique_options:\n+ -isysroot {p}/nonexistent -idirafter {p}/include -idirafter {p}/opt/glibc/include\n\n*link_libgcc:\n-nostdlib -L{l} -L{p}/opt/glibc/lib -L{p}/lib/gcc/10 -L{p}/lib\n\n*link:\n+ --dynamic-linker {p}/lib/ld.so -rpath {p}/lib/gcc/10 -rpath {p}/lib\n\n"
                )
            };
            assert_eq!(fs::read_to_string(libgcc.join("specs")).unwrap(), expected);
        }
    }

    #[test]
    fn glibc_compiles_locales_and_links_time_zones() {
        for (name, expected) in [
            (
                "glibc",
                "-i C -f UTF-8 C.UTF-8\n-i de_DE -f UTF-8 de_DE.utf8\n-i en_US -f UTF-8 en_US.UTF-8\n-i fr_FR fr_FR\n",
            ),
            (
                "glibc@2.17",
                "-i de_DE -f UTF-8 de_DE.utf8\n-i en_US -f UTF-8 en_US.UTF-8\n",
            ),
        ] {
            let (_dir, config, keg) = fixture(name, "2.39");
            let p = &config.paths.prefix;
            let log = p.join("localedef.log");
            script(
                &keg.join("bin/localedef"),
                &format!("echo \"$*\" >> '{}'\n", log.display()),
            );
            fs::create_dir_all(keg.join("share")).unwrap();
            fs::create_dir_all(p.join("etc")).unwrap();
            let env = [
                ("LANG", "de_DE.utf8"),
                ("LC_ALL", "C"),
                ("LC_CTYPE", "C.UTF-8"),
                ("LC_TIME", "en_US.UTF-8"),
                ("HOMEBREW_LANG", "fr_FR"),
                ("LANGUAGE", "es_ES"),
            ];
            let vars = || env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            let ctx = ActionContext {
                config: &config,
                keg: &keg,
                name,
                version: "2.39",
            };
            configure_glibc_runtime(&ctx, vars()).unwrap();
            assert_eq!(fs::read_to_string(&log).unwrap(), expected);
            assert!(keg.join("lib/locale").is_dir());
            for (source, target) in [
                ("/etc/localtime", p.join("etc/localtime")),
                ("/usr/share/zoneinfo", keg.join("share/zoneinfo")),
            ] {
                if Path::new(source).exists() {
                    assert_eq!(fs::read_link(&target).unwrap(), Path::new(source));
                }
            }
            // Links that exist are kept.
            configure_glibc_runtime(&ctx, vars()).unwrap();
        }
    }

    #[test]
    fn clang_writes_config_files_unless_all_exist() {
        let (_dir, mut config, keg) = fixture("llvm@21", "21.1.8");
        config.platform = Platform {
            os: Os::Macos,
            arch: Arch::Arm64,
            macos_version: Some((14, 2)),
        };
        let release = Command::new("uname").arg("-r").output().unwrap().stdout;
        let kernel = Version::new(String::from_utf8_lossy(&release).trim()).major();
        let dir = config.paths.prefix.join("etc/clang");
        let run_step = |config: &Config| {
            let ctx = ActionContext {
                config,
                keg: &keg,
                name: "llvm@21",
                version: "21.1.8",
            };
            assert!(run("configure_clang_system", &Value::Null, &ctx).unwrap());
        };
        run_step(&config);

        let default = "-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX14.sdk\n";
        fs::write(config.paths.prefix.join("probe"), "").unwrap();
        let new_file_mode = mode(&config.paths.prefix.join("probe"));
        for arch in ["arm64", "x86_64", "aarch64"] {
            for system in [format!("darwin{kernel}"), "macosx14".to_owned()] {
                let file = dir.join(format!("{arch}-apple-{system}.cfg"));
                assert_eq!(fs::read_to_string(&file).unwrap(), default);
                assert_eq!(mode(&file), new_file_mode);
            }
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 6);

        // All six present: nothing is written.
        let edited = dir.join("arm64-apple-macosx14.cfg");
        fs::write(&edited, "custom").unwrap();
        run_step(&config);
        assert_eq!(fs::read_to_string(&edited).unwrap(), "custom");

        // One missing: all six are written again.
        fs::remove_file(dir.join(format!("x86_64-apple-darwin{kernel}.cfg"))).unwrap();
        run_step(&config);
        assert_eq!(fs::read_to_string(&edited).unwrap(), default);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 6);

        // Before Big Sur the minor version is part of the name.
        config.platform.macos_version = Some((10, 15));
        run_step(&config);
        assert_eq!(
            fs::read_to_string(dir.join("aarch64-apple-macosx10.15.cfg")).unwrap(),
            "-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX10.15.sdk\n"
        );

        // Linux: nothing to do.
        fs::remove_dir_all(&dir).unwrap();
        config.platform.os = Os::Linux;
        run_step(&config);
        assert!(!dir.exists());
    }

    #[test]
    fn php_configures_pear_pecl_and_opcache() {
        let (_dir, config, keg) = fixture("php@8.4", "8.4.28");
        let p = config.paths.prefix.clone();
        let log = p.join("pear.log");
        script(
            &keg.join("bin/php-config"),
            "[ \"$1\" = --extension-dir ] && echo /build/lib/php/20240924\n",
        );
        script(
            &keg.join("bin/pear"),
            &format!("echo \"$*\" >> '{}'\n", log.display()),
        );
        let pear_prefix = keg.join("share/php@8.4/pear");
        fs::create_dir_all(pear_prefix.join(".channels/.alias")).unwrap();
        fs::create_dir_all(pear_prefix.join("data/PEAR")).unwrap();
        fs::write(pear_prefix.join("data/PEAR/package.xml"), "xml").unwrap();
        for (file, file_mode) in [
            (".depdb", 0o444),
            (".channels/pear.php.net.reg", 0o400),
            (".channels/.alias/pear.txt", 0o400),
        ] {
            fs::write(pear_prefix.join(file), file).unwrap();
            fs::set_permissions(pear_prefix.join(file), Permissions::from_mode(file_mode)).unwrap();
        }
        for dir in [".channels/.alias", ".channels"] {
            fs::set_permissions(pear_prefix.join(dir), Permissions::from_mode(0o700)).unwrap();
        }
        fs::create_dir_all(keg.join("lib/php/20240924")).unwrap();
        fs::write(keg.join("lib/php/20240924/opcache.so"), "").unwrap();
        fs::create_dir_all(p.join("opt")).unwrap();
        std::os::unix::fs::symlink(&keg, p.join("opt/php@8.4")).unwrap();
        fs::create_dir_all(p.join("share")).unwrap();
        let ctx = ActionContext {
            config: &config,
            keg: &keg,
            name: "php@8.4",
            version: "8.4.28",
        };
        assert!(run("configure_php", &Value::Null, &ctx).unwrap());

        for dir in [".channels", ".channels/.alias"] {
            assert_eq!(mode(&pear_prefix.join(dir)), 0o755);
        }
        for file in [
            ".depdb",
            ".channels/pear.php.net.reg",
            ".channels/.alias/pear.txt",
        ] {
            assert_eq!(mode(&pear_prefix.join(file)), 0o644);
        }
        let pecl = p.join("lib/php/pecl");
        assert_eq!(fs::read_link(keg.join("pecl")).unwrap(), pecl);
        assert!(pecl.join("20240924").is_dir());
        let pear = p.join("share/pear@8.4");
        assert_eq!(fs::read_to_string(pear.join(".depdb")).unwrap(), ".depdb");
        assert_eq!(
            fs::read_to_string(pear.join("data/PEAR/package.xml")).unwrap(),
            "xml"
        );
        for dir in ["doc", "data", "cfg", "htdocs", "test"] {
            assert!(pear.join(dir).is_dir(), "{dir}");
        }
        assert!(!p.join("share/man").exists());
        let (pd, pear_d, opt) = (
            p.display(),
            pear.display(),
            p.join("opt/php@8.4").display().to_string(),
        );
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!(
                "config-set php_ini {pd}/etc/php/8.4/php.ini system\n\
                 config-set php_dir {pear_d} system\n\
                 config-set doc_dir {pear_d}/doc system\n\
                 config-set ext_dir {pd}/lib/php/pecl/20240924 system\n\
                 config-set bin_dir {opt}/bin system\n\
                 config-set data_dir {pear_d}/data system\n\
                 config-set cfg_dir {pear_d}/cfg system\n\
                 config-set www_dir {pear_d}/htdocs system\n\
                 config-set man_dir {pd}/share/man system\n\
                 config-set test_dir {pear_d}/test system\n\
                 config-set php_bin {opt}/bin/php system\n\
                 update-channels\n"
            )
        );
        let ini = p.join("etc/php/8.4/conf.d/ext-opcache.ini");
        let line = format!("zend_extension=\"{opt}/lib/php/20240924/opcache.so\"");
        assert_eq!(
            fs::read_to_string(&ini).unwrap(),
            format!("[opcache]\n{line}\n")
        );

        // A second run keeps the user's settings and fixes only the path.
        fs::write(
            &ini,
            "[opcache]\n  zend_extension = /old/opcache.so\nopcache.enable=1\n",
        )
        .unwrap();
        assert!(run("configure_php", &Value::Null, &ctx).unwrap());
        assert_eq!(
            fs::read_to_string(&ini).unwrap(),
            format!("[opcache]\n{line}\nopcache.enable=1\n")
        );
        assert_eq!(fs::read_link(keg.join("pecl")).unwrap(), pecl);
    }

    #[test]
    fn cpython_bootstraps_pip_setuptools_and_wheel() {
        let (_dir, mut config, keg) = fixture("python@3.9", "3.9.25");
        config.platform.os = Os::Macos;
        let p = config.paths.prefix.clone();
        let lib_cellar = keg.join("Frameworks/Python.framework/Versions/3.9/lib/python3.9");
        let bundled = lib_cellar.join("ensurepip/_bundled");
        let libexec = keg.join("libexec");
        for dir in [
            lib_cellar.join("site-packages"),
            lib_cellar.join("distutils"),
            lib_cellar.join("venv/scripts/common"),
            bundled.clone(),
            libexec.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        for file in [
            bundled.join("setuptools-58.1.0-py3-none-any.whl"),
            bundled.join("pip-23.0.1-py3-none-any.whl"),
            libexec.join("wheel-0.45.1-py3-none-any.whl"),
            lib_cellar.join("site-packages/README.txt"),
        ] {
            fs::write(file, "").unwrap();
        }
        for script_file in ["common/activate", ".hidden"] {
            let path = lib_cellar.join("venv/scripts").join(script_file);
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();
        }
        let site = p.join("lib/python3.9/site-packages");
        for dir in ["pip-20.0.dist-info", "wheel", "setuptools_scm"] {
            fs::create_dir_all(site.join(dir)).unwrap();
        }
        for file in ["sitecustomize.pyc", "keep.pth"] {
            fs::write(site.join(file), "").unwrap();
        }
        let log = p.join("python.log");
        script(
            &keg.join("bin/python3.9"),
            &format!(
                r#"echo "$*" >> '{}'
if [ "$2" = pip ]; then
  for arg in "$@"; do case "$arg" in --target=*) target="${{arg#--target=}}" ;; esac; done
  mkdir -p "$target/bin" "$target/setuptools/_distutils/command"
  touch "$target/bin/pip" "$target/bin/pip3" "$target/bin/pip3.9" "$target/bin/wheel"
  printf 'def enabled():\n    homebrew_prefix = "/opt/homebrew"\n    return True\n' > "$target/setuptools/_distutils/command/_framework_compat.py"
fi
"#,
                log.display()
            ),
        );
        let ctx = ActionContext {
            config: &config,
            keg: &keg,
            name: "python@3.9",
            version: "3.9.25",
        };
        assert!(run("bootstrap_cpython", &Value::Null, &ctx).unwrap());

        let link = fs::read_link(lib_cellar.join("site-packages")).unwrap();
        assert!(link.is_relative());
        assert_eq!(lib_cellar.join(link).canonicalize().unwrap(), site);
        for gone in ["pip-20.0.dist-info", "wheel", "sitecustomize.pyc", "bin"] {
            assert!(!site.join(gone).exists(), "{gone}");
        }
        for kept in ["setuptools_scm", "keep.pth"] {
            assert!(site.join(kept).exists(), "{kept}");
        }
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!(
                "-Im ensurepip\n-Im pip install -v --no-deps --no-index --upgrade --isolated --target={} {}/setuptools-58.1.0-py3-none-any.whl {}/pip-23.0.1-py3-none-any.whl {}/wheel-0.45.1-py3-none-any.whl\n",
                site.display(),
                bundled.display(),
                bundled.display(),
                libexec.display()
            )
        );
        let bin = keg.join("bin");
        for present in ["pip3.9", "wheel3.9"] {
            assert!(bin.join(present).is_file(), "{present}");
        }
        for absent in ["pip", "pip3", "wheel"] {
            assert!(!bin.join(absent).exists(), "{absent}");
        }
        for (short, target) in [
            ("pip", "pip3.9"),
            ("pip3", "pip3.9"),
            ("wheel", "wheel3.9"),
            ("wheel3", "wheel3.9"),
        ] {
            assert_eq!(
                fs::read_link(libexec.join("bin").join(short)).unwrap(),
                Path::new("../../bin").join(target)
            );
        }
        for name in ["pip3.9", "wheel3.9"] {
            assert_eq!(
                fs::read_link(p.join("bin").join(name)).unwrap(),
                Path::new("../Cellar/python@3.9/3.9.25/bin").join(name)
            );
        }
        assert_eq!(
            mode(&lib_cellar.join("venv/scripts/common/activate")),
            0o644
        );
        assert_eq!(mode(&lib_cellar.join("venv/scripts/.hidden")), 0o444);
        let pd = p.display();
        assert_eq!(
            fs::read_to_string(lib_cellar.join("distutils/distutils.cfg")).unwrap(),
            format!(
                "[install]\nprefix={pd}\n[build_ext]\ninclude_dirs={pd}/include:{pd}/opt/openssl@3/include:{pd}/opt/sqlite/include\nlibrary_dirs={pd}/lib:{pd}/opt/openssl@3/lib:{pd}/opt/sqlite/lib\n"
            )
        );
        assert_eq!(
            fs::read_to_string(site.join("setuptools/_distutils/command/_framework_compat.py"))
                .unwrap(),
            format!("def enabled():\n    homebrew_prefix = '{pd}'\n    return True\n")
        );

        // A missing bundled wheel stops the bootstrap.
        fs::remove_file(libexec.join("wheel-0.45.1-py3-none-any.whl")).unwrap();
        let error = run("bootstrap_cpython", &Value::Null, &ctx).unwrap_err();
        assert!(
            error.to_string().contains("must match exactly one path"),
            "{error}"
        );
    }

    #[test]
    fn pypy_installs_bundled_setuptools_and_pip() {
        let (_dir, config, keg) = fixture("pypy3.10", "7.3.19");
        let p = config.paths.prefix.clone();
        let libexec = keg.join("libexec");
        let lib_pypy = libexec.join("lib/pypy3.10");
        fs::create_dir_all(lib_pypy.join("site-packages")).unwrap();
        fs::create_dir_all(lib_pypy.join("distutils")).unwrap();
        let scripts = p.join("share/pypy3.10");
        let log = p.join("pypy.log");
        script(
            &keg.join("bin/pypy3.10"),
            &format!(
                r#"if [ "$1" = -c ]; then echo "$2" >> '{log}'; exit 1; fi
echo "$(basename "$PWD") $*" >> '{log}'
if [ "$(basename "$PWD")" = pip-24.0 ]; then touch '{scripts}/pip3.10'; fi
"#,
                log = log.display(),
                scripts = scripts.display()
            ),
        );
        let sources = p.join("sources");
        fs::create_dir_all(sources.join("flat")).unwrap();
        fs::create_dir_all(sources.join("pip-24.0")).unwrap();
        for file in ["flat/setup.py", "flat/README", "pip-24.0/setup.py"] {
            fs::write(sources.join(file), "").unwrap();
        }
        let resources = libexec.join("post-install-resources");
        fs::create_dir_all(&resources).unwrap();
        for (archive, dir, entries) in [
            (
                "setuptools.tar.gz",
                sources.join("flat"),
                vec!["setup.py", "README"],
            ),
            ("pip.tar.gz", sources.clone(), vec!["pip-24.0"]),
        ] {
            let status = Command::new("tar")
                .arg("-czf")
                .arg(resources.join(archive))
                .arg("-C")
                .arg(dir)
                .args(entries)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let ctx = ActionContext {
            config: &config,
            keg: &keg,
            name: "pypy3.10",
            version: "7.3.19",
        };
        let step = serde_json::json!({"type": "bootstrap_pypy", "abi_version": "3.10"});
        assert!(run("bootstrap_pypy", &step, &ctx).unwrap());

        let lines: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let install = " -s setup.py --no-user-cfg install --force --verbose";
        assert_eq!(
            lines[..5],
            [
                "import _sqlite3",
                "import _curses",
                "import syslog",
                "import gdbm",
                "import _tkinter"
            ]
        );
        assert!(
            lines[5].starts_with("homebrew-pypy-setuptools") && lines[5].ends_with(install),
            "{}",
            lines[5]
        );
        assert_eq!(lines[6], format!("pip-24.0{install}"));
        assert_eq!(lines.len(), 7);

        let site = p.join("lib/pypy3.10/site-packages");
        assert!(site.join(".keepme").is_file());
        let link = fs::read_link(lib_pypy.join("site-packages")).unwrap();
        assert!(link.is_relative());
        assert_eq!(lib_pypy.join(link).canonicalize().unwrap(), site);
        assert_eq!(
            fs::read_to_string(lib_pypy.join("distutils/distutils.cfg")).unwrap(),
            format!("[install]\ninstall-scripts={}\n", scripts.display())
        );
        let pip = keg.join("bin/pip_pypy3.10");
        assert!(fs::read_link(&pip).unwrap().is_relative());
        assert_eq!(
            pip.canonicalize().unwrap(),
            scripts.join("pip3.10").canonicalize().unwrap()
        );
        assert_eq!(
            fs::read_link(p.join("bin/pip_pypy3.10")).unwrap(),
            Path::new("../Cellar/pypy3.10/7.3.19/bin/pip_pypy3.10")
        );
        assert!(!keg.join("bin/pip_pypy3").exists());

        let error = run("bootstrap_pypy", &serde_json::json!({}), &ctx).unwrap_err();
        assert!(error.to_string().contains("abi_version"), "{error}");
        fs::remove_file(resources.join("pip.tar.gz")).unwrap();
        let error = run("bootstrap_pypy", &step, &ctx).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("PyPy bootstrap archive is missing"),
            "{error}"
        );
    }
}
