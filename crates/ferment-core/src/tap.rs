//! Third-party taps: git repositories of Ruby formulae and casks under
//! `<repository>/Library/Taps/<user>/homebrew-<repo>`, evaluated with the
//! `ferment-rb` Ruby subset instead of a Ruby interpreter.

use crate::cellar::{self, Keg};
use crate::config::{Arch, Config, Os, Paths};
use crate::link::{self, LinkOptions};
use crate::ui;
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `user/repo` as typed; the directory is `user/homebrew-repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapName {
    pub user: String,
    pub repo: String,
}

impl TapName {
    /// Parse `user/repo` or `user/homebrew-repo` (case-insensitive, like brew).
    pub fn parse(text: &str) -> Option<TapName> {
        let (user, repo) = text.split_once('/')?;
        if user.is_empty() || repo.is_empty() || repo.contains('/') {
            return None;
        }
        let repo = repo.to_ascii_lowercase();
        let repo = repo.strip_prefix("homebrew-").unwrap_or(&repo).to_owned();
        Some(TapName {
            user: user.to_ascii_lowercase(),
            repo,
        })
    }

    pub fn full(&self) -> String {
        format!("{}/{}", self.user, self.repo)
    }

    pub fn path(&self, paths: &Paths) -> PathBuf {
        paths
            .taps()
            .join(&self.user)
            .join(format!("homebrew-{}", self.repo))
    }

    pub fn remote(&self) -> String {
        format!("https://github.com/{}/homebrew-{}", self.user, self.repo)
    }

    pub fn is_official(&self) -> bool {
        self.user == "homebrew"
    }
}

/// Split `user/repo/name` into its tap and item name.
pub fn split_full_name(full: &str) -> Option<(TapName, String)> {
    let mut parts = full.splitn(3, '/');
    let (user, repo, name) = (parts.next()?, parts.next()?, parts.next()?);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some((
        TapName::parse(&format!("{user}/{repo}"))?,
        name.to_ascii_lowercase(),
    ))
}

/// Taps present on disk, sorted.
pub fn installed_taps(paths: &Paths) -> Vec<TapName> {
    let mut taps = Vec::new();
    let Ok(users) = std::fs::read_dir(paths.taps()) else {
        return taps;
    };
    for user in users.flatten() {
        let Ok(repos) = std::fs::read_dir(user.path()) else {
            continue;
        };
        for repo in repos.flatten() {
            let repo_name = repo.file_name().to_string_lossy().into_owned();
            if repo.path().is_dir()
                && let Some(tap) = TapName::parse(&format!(
                    "{}/{repo_name}",
                    user.file_name().to_string_lossy()
                ))
            {
                taps.push(tap);
            }
        }
    }
    taps.sort_by_key(TapName::full);
    taps
}

/// Clone a tap. Returns false when it was already tapped.
pub fn tap(paths: &Paths, tap: &TapName, url: Option<&str>, quiet: bool) -> Result<bool> {
    let dir = tap.path(paths);
    if dir.join(".git").exists() || dir.is_dir() {
        return Ok(false);
    }
    if tap.is_official() && matches!(tap.repo.as_str(), "core" | "cask") {
        bail!(
            "Tapping {} is not allowed: ferment reads homebrew/core and homebrew/cask from the signed API instead.",
            tap.full()
        );
    }
    let remote = url.map_or_else(|| tap.remote(), str::to_owned);
    if !quiet {
        ui::ohai(&format!("Tapping {}", tap.full()));
    }
    let parent = dir.parent().context("a tap path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let status = Command::new("git")
        .args(["clone", "--origin=origin", "--template=", "--config", "core.fsmonitor=false", "--quiet", "--end-of-options"])
        .arg(&remote)
        .arg(&dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .with_context(|| "run git to clone the tap. Install git (Xcode Command Line Tools on macOS) and try again".to_owned())?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&dir);
        bail!(
            "git could not clone {remote} ({status}).\nCheck that the repository exists and is public, or pass its URL: fm tap {} <url>",
            tap.full()
        );
    }
    if !quiet {
        let formulae = rb_files(&formula_dir(&dir), true).len();
        let casks = rb_files(&dir.join("Casks"), true).len();
        println!(
            "Tapped {formulae} formula{} and {casks} cask{}.",
            if formulae == 1 { "" } else { "e" },
            if casks == 1 { "" } else { "s" }
        );
    }
    Ok(true)
}

/// Remove a tap. Refuses while formulae or casks from it are installed,
/// unless `force`.
pub fn untap(paths: &Paths, tap: &TapName, force: bool) -> Result<()> {
    let dir = tap.path(paths);
    if !dir.is_dir() {
        bail!(
            "No available tap {}.\nRun `fm tap` to list the taps that are installed",
            tap.full()
        );
    }
    if !force {
        let full = tap.full();
        let installed: Vec<String> = cellar::installed_formulae(paths)
            .into_iter()
            .filter(|name| {
                cellar::current_keg(paths, name)
                    .and_then(|keg| keg.receipt())
                    .is_some_and(|receipt| receipt.tap() == Some(full.as_str()))
            })
            .collect();
        if !installed.is_empty() {
            bail!(
                "Refusing to untap {full} because it contains the following installed formulae:\n  {}\nUninstall them first, or run `fm untap --force {full}`",
                installed.join("\n  ")
            );
        }
    }
    let files = rb_files(&formula_dir(&dir), true).len() + rb_files(&dir.join("Casks"), true).len();
    std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    if let Some(user_dir) = dir.parent() {
        let _ = std::fs::remove_dir(user_dir);
    }
    println!(
        "Untapping {}...\nUntapped {files} formulae and casks.",
        tap.full()
    );
    Ok(())
}

/// brew's formula directory: `Formula/`, then `HomebrewFormula/`, then the root.
fn formula_dir(tap_dir: &Path) -> PathBuf {
    ["Formula", "HomebrewFormula"]
        .iter()
        .map(|dir| tap_dir.join(dir))
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| tap_dir.to_path_buf())
}

/// `*.rb` files under `dir` (recursively unless it is the tap root).
fn rb_files(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if recursive && !entry.file_name().to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|ext| ext == "rb") {
                out.push(path);
            }
        }
    }
    out
}

pub fn find_formula_file(paths: &Paths, tap: &TapName, name: &str) -> Option<PathBuf> {
    let dir = tap.path(paths);
    let formula_dir = formula_dir(&dir);
    let recursive = formula_dir != dir;
    rb_files(&formula_dir, recursive).into_iter().find(|path| {
        path.file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
    })
}

pub fn find_cask_file(paths: &Paths, tap: &TapName, token: &str) -> Option<PathBuf> {
    rb_files(&tap.path(paths).join("Casks"), true)
        .into_iter()
        .find(|path| {
            path.file_stem()
                .is_some_and(|stem| stem.eq_ignore_ascii_case(token))
        })
}

/// The `ferment-rb` view of this machine.
pub fn host(config: &Config) -> ferment_rb::Host {
    ferment_rb::Host {
        os: match config.platform.os {
            Os::Macos => ferment_rb::Os::Macos,
            Os::Linux => ferment_rb::Os::Linux,
        },
        arch: match config.platform.arch {
            Arch::Arm64 => ferment_rb::Arch::Arm64,
            Arch::X86_64 => ferment_rb::Arch::X86_64,
        },
        macos_version: config.platform.macos_version,
        avx2: {
            #[cfg(target_arch = "x86_64")]
            let avx2 = std::arch::is_x86_feature_detected!("avx2");
            #[cfg(not(target_arch = "x86_64"))]
            let avx2 = false;
            avx2
        },
        rosetta: false,
    }
}

/// A formula loaded from a tap.
pub struct TapFormula {
    pub tap: TapName,
    pub name: String,
    pub file: PathBuf,
    pub def: ferment_rb::FormulaDef,
    pub record: Value,
}

/// Load `user/repo/name`, tapping `user/repo` first when needed.
pub fn load_formula(config: &Config, full_name: &str, quiet: bool) -> Result<TapFormula> {
    let (tap_name, name) = split_full_name(full_name)
        .ok_or_else(|| anyhow!("{full_name} is not a tap formula name. Use user/repo/formula, for example racetozero/tap/ferment"))?;
    tap(&config.paths, &tap_name, None, quiet)?;
    let file = find_formula_file(&config.paths, &tap_name, &name).ok_or_else(|| {
        anyhow!("No available formula with the name \"{full_name}\".\nThe tap {} has no Formula/{name}.rb", tap_name.full())
    })?;
    let source =
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let def = ferment_rb::load_formula(&source, &name, &host(config))
        .map_err(|error| anyhow!("{} ({}): {error}", full_name, file.display()))?;
    let record = def.to_api_record();
    Ok(TapFormula {
        tap: tap_name,
        name,
        file,
        def,
        record,
    })
}

/// Core dependencies of a tap formula, runtime only.
pub fn runtime_dependency_names(record: &Value) -> Vec<String> {
    record
        .get("stable_dependencies")
        .and_then(Value::as_array)
        .map(|deps| {
            deps.iter()
                .filter_map(crate::api::parse_dependency)
                .filter(|dep| dep.tags.is_runtime() && !dep.name.starts_with(':'))
                .map(|dep| dep.name)
                .collect()
        })
        .unwrap_or_default()
}

/// Download (or reuse) a source archive and verify its sha256.
fn fetch_source(
    config: &Config,
    name: &str,
    version: &str,
    url: &str,
    sha256: Option<&str>,
) -> Result<PathBuf> {
    let file_name = {
        let last = url
            .rsplit('/')
            .next()
            .unwrap_or("source")
            .split(['?', '#'])
            .next()
            .unwrap_or("source");
        let ext = [".tar.gz", ".tar.xz", ".tar.bz2", ".tgz", ".zip", ".tar"]
            .iter()
            .find(|ext| last.ends_with(**ext))
            .copied()
            .unwrap_or("");
        format!("{name}--{version}{ext}")
    };
    let cache = crate::download::cache_path(config, url, &file_name);
    let check = |path: &Path| -> Result<bool> {
        let Some(expected) = sha256 else {
            return Ok(true);
        };
        use sha2::Digest as _;
        let bytes = std::fs::read(path)?;
        let actual: String = sha2::Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok(actual == expected)
    };
    if cache.is_file() && check(&cache)? {
        return Ok(cache);
    }
    std::fs::create_dir_all(config.paths.downloads())?;
    let runtime = crate::runtime()?;
    let bytes = runtime.block_on(async {
        let client = crate::http::client()?;
        let response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("download {url}"))?;
        let response = response
            .error_for_status()
            .with_context(|| format!("download {url}"))?;
        anyhow::Ok(
            response
                .bytes()
                .await
                .with_context(|| format!("read {url}"))?,
        )
    })?;
    crate::store::write_atomic(&cache, &bytes)?;
    if !check(&cache)? {
        let _ = std::fs::remove_file(&cache);
        bail!(
            "SHA256 mismatch for {url}. The formula's sha256 does not match the download; the tap may be out of date (run `fm update`) or the file was changed in transit"
        );
    }
    let link = config.paths.cache.join(&file_name);
    let _ = std::fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(
        Path::new("downloads").join(cache.file_name().unwrap_or_default()),
        &link,
    );
    Ok(cache)
}

/// Unpack a source archive into `dir` and return the build directory:
/// the single top-level directory if there is exactly one, else `dir`.
fn unpack_source(archive: &Path, dir: &Path) -> Result<PathBuf> {
    let name = archive.to_string_lossy();
    let status = if name.ends_with(".zip") {
        // Native, so Linux needs no `unzip` (brew installs one as a dependency).
        let file =
            std::fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
        zip::ZipArchive::new(file)
            .and_then(|mut zip| zip.extract(dir))
            .with_context(|| format!("extract the zip archive {}", archive.display()))?;
        Ok(std::process::ExitStatus::default())
    } else if [".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar"]
        .iter()
        .any(|ext| name.ends_with(ext))
    {
        Command::new("tar")
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(dir)
            .status()
    } else {
        // A bare file (for example a single binary download).
        let target = dir.join(
            archive
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .split("--")
                .last()
                .unwrap_or("download"),
        );
        std::fs::copy(archive, &target)?;
        return Ok(dir.to_path_buf());
    }
    .with_context(|| format!("run the extractor for {}", archive.display()))?;
    if !status.success() {
        bail!("could not extract {} ({status})", archive.display());
    }
    let entries: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|entry| entry.file_name() != "__MACOSX")
        .collect();
    Ok(match entries.as_slice() {
        [only] if only.file_type().is_ok_and(|kind| kind.is_dir()) => only.path(),
        _ => dir.to_path_buf(),
    })
}

/// Install a tap formula: download its source, run its `def install`,
/// write the receipt, and link it.
pub fn install_formula(
    config: &Config,
    formula: &TapFormula,
    on_request: bool,
    quiet: bool,
) -> Result<Keg> {
    let paths = &config.paths;
    let version = formula
        .def
        .version()
        .map(str::to_owned)
        .or_else(|| {
            formula
                .record
                .get("stable_version")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            anyhow!(
                "{} has no version. Add `version \"x.y\"` to the formula",
                formula.name
            )
        })?;
    let revision = formula
        .record
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let pkg_version = if revision > 0 {
        format!("{version}_{revision}")
    } else {
        version.clone()
    };
    let url = formula.def.source_url().ok_or_else(|| {
        anyhow!(
            "{} has no url for this platform ({})",
            formula.name,
            config.platform.bottle_tag()
        )
    })?;
    let archive = fetch_source(
        config,
        &formula.name,
        &version,
        url,
        formula.def.source_sha256(),
    )?;
    let work = tempfile::Builder::new()
        .prefix(&format!("ferment-{}-", formula.name))
        .tempdir_in(&config.paths.temp)
        .with_context(|| {
            format!(
                "create a build directory in {}",
                config.paths.temp.display()
            )
        })?;
    let build_dir = unpack_source(&archive, work.path())?;

    let keg = Keg::new(paths, &formula.name, &pkg_version);
    if keg.path.exists() {
        crate::install::make_writable_and_remove(&keg.path)?;
    }
    std::fs::create_dir_all(&keg.path).with_context(|| format!("create {}", keg.path.display()))?;
    if !quiet {
        ui::ohai(&format!(
            "Installing {}",
            formula.tap.full() + "/" + &formula.name
        ));
    }
    let context = ferment_rb::InstallContext {
        name: formula.name.clone(),
        version: version.clone(),
        keg: keg.path.clone(),
        homebrew_prefix: paths.prefix.clone(),
        cellar: paths.cellar.clone(),
        build_dir: build_dir.clone(),
        env: Vec::new(),
        verbose: false,
    };
    if let Err(error) = formula.def.run_install(&context) {
        let _ = crate::install::make_writable_and_remove(&keg.path);
        let _ = std::fs::remove_dir(paths.cellar.join(&formula.name));
        bail!("{}: `def install` failed: {error}", formula.name);
    }
    // brew copies top-level metafiles (README, LICENSE, ...) into the keg.
    if let Ok(entries) = std::fs::read_dir(&build_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let stem = file_name.split('.').next().unwrap_or("");
            let is_meta = matches!(
                stem,
                "readme"
                    | "license"
                    | "licence"
                    | "copying"
                    | "copyright"
                    | "changelog"
                    | "changes"
                    | "news"
                    | "authors"
                    | "notice"
            );
            if is_meta && entry.path().is_file() && !keg.path.join(entry.file_name()).exists() {
                let _ = std::fs::copy(entry.path(), keg.path.join(entry.file_name()));
            }
        }
    }
    std::fs::create_dir_all(keg.path.join(".brew"))?;
    std::fs::copy(
        &formula.file,
        keg.path.join(".brew").join(format!("{}.rb", formula.name)),
    )?;
    // Same entry shape as core receipts, so brew's dependents checks read them.
    let index = crate::store::open_index(config).ok();
    let runtime_dependencies: Vec<Value> = runtime_dependency_names(&formula.record)
        .into_iter()
        .map(|dep| {
            let found = index
                .as_ref()
                .and_then(|index| index.formula_id(&dep).map(|id| (index, id)));
            let Some((index, id)) = found else {
                return json!({"full_name": dep, "declared_directly": true});
            };
            json!({
                "full_name": dep,
                "version": index.formula_version(id),
                "revision": index.formula_revision(id),
                "bottle_rebuild": index.formula_rebuild(id),
                "pkg_version": index.formula_pkg_version(id),
                "declared_directly": true,
            })
        })
        .collect();
    let receipt = json!({
        "homebrew_version": format!("ferment {}", env!("CARGO_PKG_VERSION")),
        "used_options": [],
        "unused_options": [],
        "built_as_bottle": false,
        "poured_from_bottle": false,
        "loaded_from_api": false,
        "loaded_from_internal_api": false,
        "installed_on_request": on_request,
        "changed_files": [],
        "time": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "source_modified_time": 0,
        "compiler": "clang",
        "aliases": [],
        "runtime_dependencies": runtime_dependencies,
        "source": {
            "spec": "stable",
            "versions": {"stable": version, "head": null, "version_scheme": 0, "compatibility_version": null},
            "path": formula.file.to_string_lossy(),
            "tap_git_head": null,
            "tap": formula.tap.full(),
        },
        "arch": config.platform.arch_name(),
        "built_on": {"os": if config.platform.is_macos() { "Macintosh" } else { "Linux" }},
    });
    crate::receipt::write(&keg.path, &receipt)?;
    // Replace any older linked version.
    if let Some(old) =
        cellar::linked_version(paths, &formula.name).filter(|old| *old != pkg_version)
    {
        link::unlink(paths, &Keg::new(paths, &formula.name, &old), false)?;
    }
    link::optlink(paths, &keg, &[])?;
    let keg_only = formula.record.get("keg_only_args").is_some();
    if !keg_only && let Err(error) = link::link(paths, &keg, LinkOptions::default()) {
        ui::error(&format!(
            "The `fm link` step did not complete successfully\nThe formula built, but is not symlinked into {}\n{error:#}",
            paths.prefix.display()
        ));
    }
    if formula.def.has_post_install()
        && let Err(error) = formula.def.run_post_install(&context)
    {
        ui::warn(&format!(
            "The post-install step did not complete successfully\n{error}\nYou can try again using:\n  fm postinstall {}",
            formula.name
        ));
    }
    if !quiet {
        let badge = if ui::emoji() { "🍺  " } else { "" };
        println!("{badge}{}: {}", keg.path.display(), cellar::abv(&keg.path));
        if let Ok(Some(caveats)) = formula.def.caveats(&context) {
            ui::ohai("Caveats");
            println!("{}", caveats.trim_end());
        }
    }
    Ok(keg)
}

/// Installed formulae that came from a tap (receipt `source.tap` is not
/// `homebrew/core`), as `(full name, installed version, tap version)` for
/// those whose tap file now has a newer version.
pub fn outdated_formulae(config: &Config) -> Vec<(String, String, String)> {
    let paths = &config.paths;
    let host = host(config);
    let mut outdated = Vec::new();
    for name in cellar::installed_formulae(paths) {
        let Some(keg) = cellar::current_keg(paths, &name) else {
            continue;
        };
        let Some(receipt) = keg.receipt() else {
            continue;
        };
        let Some(tap_name) = receipt
            .tap()
            .filter(|tap| *tap != "homebrew/core")
            .and_then(TapName::parse)
        else {
            continue;
        };
        let Some(file) = find_formula_file(paths, &tap_name, &name) else {
            continue;
        };
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(def) = ferment_rb::load_formula(&source, &name, &host) else {
            continue;
        };
        let Some(latest) = def.version().map(str::to_owned) else {
            continue;
        };
        if crate::version::compare_pkg_versions(&keg.version, &latest) == std::cmp::Ordering::Less {
            outdated.push((
                format!("{}/{name}", tap_name.full()),
                keg.version.clone(),
                latest,
            ));
        }
    }
    outdated
}

/// The `user/repo/name` an installed tap formula came from.
pub fn installed_full_name(paths: &Paths, name: &str) -> Option<String> {
    let receipt = cellar::current_keg(paths, name)?.receipt()?;
    let tap = receipt.tap().filter(|tap| *tap != "homebrew/core")?;
    Some(format!("{tap}/{name}"))
}

/// `git pull --ff-only` every installed tap in parallel. Returns the taps
/// that changed and the errors of those that failed.
pub fn update_all(paths: &Paths) -> (Vec<String>, Vec<String>) {
    let taps = installed_taps(paths);
    let results: Vec<(
        String,
        std::io::Result<std::process::Output>,
        Option<String>,
    )> = std::thread::scope(|scope| {
        let handles: Vec<_> = taps
            .iter()
            .map(|tap| {
                let dir = tap.path(paths);
                scope.spawn(move || {
                    let head = |dir: &Path| {
                        Command::new("git")
                            .arg("-C")
                            .arg(dir)
                            .args(["rev-parse", "HEAD"])
                            .output()
                            .ok()
                            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    };
                    let before = head(&dir);
                    let output = Command::new("git")
                        .arg("-C")
                        .arg(&dir)
                        .args(["pull", "--quiet", "--ff-only"])
                        .env("GIT_TERMINAL_PROMPT", "0")
                        .output();
                    let after = head(&dir);
                    (
                        tap.full(),
                        output,
                        (before != after).then_some(String::new()),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    });
    let mut changed = Vec::new();
    let mut errors = Vec::new();
    for (name, output, moved) in results {
        match output {
            Ok(output) if output.status.success() => {
                if moved.is_some() {
                    changed.push(name);
                }
            }
            Ok(output) => errors.push(format!(
                "{name}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(error) => errors.push(format!("{name}: could not run git ({error})")),
        }
    }
    (changed, errors)
}

/// Load `user/repo/token` from its tap (tapping it first) and return the
/// token and the cask in Homebrew's API JSON shape.
pub fn load_cask_json(config: &Config, full_name: &str, quiet: bool) -> Result<(String, Vec<u8>)> {
    let (tap_name, token) = split_full_name(full_name)
        .ok_or_else(|| anyhow!("{full_name} is not a tap cask name. Use user/repo/token"))?;
    tap(&config.paths, &tap_name, None, quiet)?;
    let file = find_cask_file(&config.paths, &tap_name, &token).ok_or_else(|| {
        anyhow!(
            "Cask '{full_name}' is unavailable: the tap {} has no Casks/{token}.rb",
            tap_name.full()
        )
    })?;
    let source =
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let def = ferment_rb::load_cask(&source, &token, &host(config))
        .map_err(|error| anyhow!("{full_name} ({}): {error}", file.display()))?;
    let mut record = def.to_api_record();
    if let Some(object) = record.as_object_mut() {
        object
            .entry("tap_string")
            .or_insert_with(|| Value::String(tap_name.full()));
    }
    Ok((token, serde_json::to_vec(&record)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_names_follow_brew() {
        let tap = TapName::parse("RaceToZero/homebrew-Tap").unwrap();
        assert_eq!(tap.full(), "racetozero/tap");
        assert_eq!(tap.remote(), "https://github.com/racetozero/homebrew-tap");
        let (tap, name) = split_full_name("hashicorp/tap/vault").unwrap();
        assert_eq!(
            (tap.full().as_str(), name.as_str()),
            ("hashicorp/tap", "vault")
        );
        assert!(split_full_name("wget").is_none());
    }
}
