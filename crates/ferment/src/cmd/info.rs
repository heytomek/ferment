//! `info`/`abv`, `desc` and `home`.

use super::Ctx;
use super::search::{self, Field, Query};
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::query::installed::{self, Rack};
use ferment_core::query::json;
use ferment_core::query::names::{self, Only, Package};
use std::io::Write as _;

mod human {
    use super::*;
    use ferment_core::api::DepTags;
    use ferment_core::config::Paths;
    use ferment_core::index::{CaskId, FormulaId, Index, formula_flags};
    use ferment_core::query::installed::InstalledCask;
    use ferment_core::query::json::Lifecycle;
    use ferment_core::query::term;
    use serde_json::Value;

    const FORMULA_REASONS: &[(&str, &str)] = &[
        ("does_not_build", "does not build"),
        ("no_license", "has no license"),
        ("repo_archived", "has an archived upstream repository"),
        ("repo_removed", "has a removed upstream repository"),
        ("unmaintained", "is not maintained upstream"),
        ("unreachable", "is no longer reliably reachable upstream"),
        ("unsupported", "is not supported upstream"),
        ("deprecated_upstream", "is deprecated upstream"),
        ("versioned_formula", "is a versioned formula"),
        (
            "checksum_mismatch",
            "was built with an initially released source file that had a different checksum than the current one. Upstream's repository might have been compromised. We can re-package this once upstream has confirmed that they retagged their release",
        ),
    ];
    const CASK_REASONS: &[(&str, &str)] = &[
        ("discontinued", "is discontinued upstream"),
        (
            "moved_to_mas",
            "is now exclusively distributed on the Mac App Store",
        ),
        ("no_longer_available", "is no longer available upstream"),
        (
            "no_longer_meets_criteria",
            "no longer meets the criteria for acceptable casks",
        ),
        ("unmaintained", "is not maintained upstream"),
        (
            "fails_gatekeeper_check",
            "does not pass the macOS Gatekeeper check",
        ),
        ("unreachable", "is no longer reliably reachable upstream"),
    ];

    /// brew's `DeprecateDisable.message`, capitalised, for a record.
    fn lifecycle_message(
        record: &Value,
        state: &Lifecycle,
        reasons: &[(&str, &str)],
    ) -> Option<String> {
        let (status, args_key, reason, formula, cask) = if state.disabled {
            (
                "disabled",
                "disable_args",
                &state.disable_reason,
                &state.disable_replacement_formula,
                &state.disable_replacement_cask,
            )
        } else if state.deprecated {
            if state.deprecate_args.is_null() {
                (
                    "deprecated",
                    "disable_args",
                    &state.deprecation_reason,
                    &state.deprecation_replacement_formula,
                    &state.deprecation_replacement_cask,
                )
            } else {
                (
                    "deprecated",
                    "deprecate_args",
                    &state.deprecation_reason,
                    &state.deprecation_replacement_formula,
                    &state.deprecation_replacement_cask,
                )
            }
        } else {
            return None;
        };
        let symbol = record
            .pointer(&format!("/{args_key}/:because"))
            .and_then(Value::as_str)
            .is_some_and(|text| text.starts_with(':'));
        let reason = reason.as_deref().map(|reason| {
            reasons
                .iter()
                .find(|(key, _)| symbol && *key == reason)
                .map_or_else(|| reason.to_owned(), |(_, text)| (*text).to_owned())
        });
        let mut message = match reason.filter(|reason| !reason.is_empty()) {
            Some(reason) => format!("{status} because it {reason}!"),
            None => format!("{status}!"),
        };
        let mut disable_date = state.disable_date.clone();
        if disable_date.is_none()
            && let Some(estimated) = state
                .deprecation_date
                .as_deref()
                .and_then(|date| term::add_months(date, 12))
            && estimated >= term::local_date()
        {
            disable_date = Some(estimated);
        }
        if let Some(date) = disable_date {
            message.push_str(&if status == "disabled" {
                format!(" It was disabled on {date}.")
            } else {
                format!(" It will be disabled on {date}.")
            });
        }
        let replacement = match (formula, cask) {
            (Some(formula), Some(cask)) if formula == cask => Some(formula.clone()),
            (Some(formula), _) => Some(format!("--formula {formula}")),
            (None, Some(cask)) => Some(format!("--cask {cask}")),
            (None, None) => None,
        };
        if let Some(replacement) = replacement {
            message.push_str(&format!("\nReplacement:\n  fm install {replacement}\n"));
        }
        let message = message.trim_end_matches('\n');
        let mut chars = message.chars();
        Some(
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default(),
        )
    }

    /// One row of the `Installed Versions` section.
    struct Row {
        name: String,
        version: String,
        size: String,
        linked: bool,
    }

    fn versions_section(rows: &[Row]) -> Option<String> {
        if rows.is_empty() {
            return None;
        }
        let name_width = rows
            .iter()
            .map(|row| term::visible_len(&row.name))
            .max()
            .unwrap_or(0);
        let version_width = rows
            .iter()
            .map(|row| row.version.chars().count())
            .max()
            .unwrap_or(0);
        let size_width = rows
            .iter()
            .map(|row| row.size.chars().count())
            .max()
            .unwrap_or(0);
        let mut lines = vec![term::ohai_title("Installed Versions")];
        for row in rows {
            let name = format!(
                "{}{}",
                row.name,
                " ".repeat(name_width - term::visible_len(&row.name))
            );
            let version = format!("{:<version_width$}", row.version);
            let size = if row.linked {
                format!(" {:<size_width$}", row.size)
            } else if row.size.is_empty() {
                String::new()
            } else {
                format!(" {}", row.size)
            };
            let mut line = format!("{name} {version}{size}");
            if row.linked {
                line.push_str(" [Linked]");
            }
            lines.push(line);
        }
        Some(lines.join("\n"))
    }

    /// Installed kegs of the formula and of its versioned siblings and
    /// unversioned parent, newest family member first (brew's
    /// `installed_section_rows`, non-verbose).
    fn formula_rows(index: &Index, paths: &Paths, id: FormulaId, record: &Value) -> Vec<Row> {
        let name = index.formula_name(id);
        let mut related: Vec<FormulaId> = vec![id];
        if let Some((parent, _)) = name.split_once('@')
            && let Some(parent_id) = index.formula_id(parent)
        {
            related.push(parent_id);
        }
        for sibling in record
            .get("versioned_formulae")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(sibling_id) = sibling
                .as_str()
                .and_then(|sibling| index.formula_id(sibling))
                && !related.contains(&sibling_id)
            {
                related.push(sibling_id);
            }
        }
        let mut installed: Vec<(FormulaId, Rack)> = related
            .into_iter()
            .filter_map(|other| {
                installed::core_rack(paths, index.formula_name(other)).map(|rack| (other, rack))
            })
            .collect();
        installed.sort_by(|(_, a), (_, b)| {
            let newest = |rack: &Rack| {
                ferment_core::version::PkgVersion::parse(
                    &rack
                        .kegs
                        .last()
                        .map(|keg| keg.version.clone())
                        .unwrap_or_default(),
                )
            };
            newest(a).compare(&newest(b))
        });
        installed.reverse();
        let mut rows = Vec::new();
        for (other, rack) in &installed {
            let outdated = !ferment_core::outdated::outdated_kegs(index, rack, *other).is_empty();
            let latest = index.formula_pkg_version(*other);
            for (position, keg) in rack.kegs.iter().rev().enumerate() {
                let newest = position == 0;
                let linked = rack.is_linked(keg);
                if !newest && !linked {
                    continue;
                }
                let name = if outdated {
                    term::pretty_upgradable(&rack.full_name())
                } else {
                    term::pretty_installed(&rack.full_name())
                };
                let mut version = keg.version.clone();
                if newest && outdated && latest != version {
                    version = format!("{version} → {latest}");
                }
                rows.push(Row {
                    name,
                    version,
                    size: format!("({})", installed::abv(&keg.path)),
                    linked,
                });
            }
        }
        rows
    }

    fn keg_only_text(name: &str, prefix: &str, args: &[Value]) -> String {
        let reason = args.first().and_then(Value::as_str).unwrap_or("");
        let explanation = args.get(1).and_then(Value::as_str).unwrap_or("");
        let because = if !explanation.is_empty() {
            explanation.trim().to_owned()
        } else {
            match reason {
                ":versioned_formula" => "this is an alternate version of another formula".to_owned(),
                ":provided_by_macos" => "macOS already provides this software and installing another version in\nparallel can cause all kinds of trouble".to_owned(),
                ":shadowed_by_macos" => "macOS provides similar software and installing this software in\nparallel can cause all kinds of trouble".to_owned(),
                other => other.strip_prefix('\\').unwrap_or(other).trim_start_matches(':').to_owned(),
            }
        };
        format!(
            "{name} is keg-only, which means it was not symlinked into {prefix},\nbecause {because}.\n"
        )
    }

    /// The service part of the caveats (`Caveats#service_caveats`).
    fn service_caveats(json: &Value, name: &str) -> Option<String> {
        let service = json
            .get("service")
            .filter(|service| service.get("run").is_some())?;
        let requires_root = service
            .get("require_root")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let label = format!("sh.brew.{name}");
        let running = std::process::Command::new("/bin/launchctl")
            .args(["list", &label])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let mut lines = Vec::new();
        if running {
            lines.push(format!("To restart {name} after an upgrade:"));
            lines.push(format!(
                "  {}fm services restart {name}",
                if requires_root { "sudo " } else { "" }
            ));
        } else if requires_root {
            lines.push(format!("To start {name} now and restart at startup:"));
            lines.push(format!("  sudo fm services start {name}"));
        } else {
            lines.push(format!("To start {name} now and restart at login:"));
            lines.push(format!("  fm services start {name}"));
        }
        let run = match service.get("run") {
            Some(Value::Array(argv)) => Some(
                argv.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Some(Value::String(command)) => Some(command.clone()),
            _ => None,
        };
        if let Some(run) = run {
            let env: String = service
                .get("environment_variables")
                .and_then(Value::as_object)
                .map(|vars| {
                    vars.iter()
                        .map(|(key, value)| format!("{key}=\"{}\" ", value.as_str().unwrap_or("")))
                        .collect()
                })
                .unwrap_or_default();
            lines.push(
                "Or, if you don't want/need a background service you can just run:".to_owned(),
            );
            lines.push(format!("  {env}{run}"));
        }
        Some(lines.join("\n") + "\n")
    }

    fn formula_info(ctx: &mut Ctx, id: FormulaId, out: &mut dyn std::io::Write) -> Result<()> {
        let config = ctx.config.clone();
        let paths = config.paths.clone();
        let index = ctx.index()?;
        let name = index.formula_name(id);
        let record: Value = serde_json::from_slice(&index.formula_json(id)?)?;
        let json = json::formula(&config, index, id)?;
        let get = |key: &str| json.get(key);
        let rack = installed::core_rack(&paths, name);
        let installed = rack.is_some();
        let outdated = rack
            .as_ref()
            .is_some_and(|rack| !ferment_core::outdated::outdated_kegs(index, rack, id).is_empty());
        let stable = get("versions")
            .and_then(|versions| versions.get("stable"))
            .and_then(Value::as_str);
        let flags = index.formula_flags(id);
        let mut versions = Vec::new();
        if let Some(stable) = stable {
            let shown = if outdated {
                index.formula_pkg_version(id)
            } else {
                stable.to_owned()
            };
            let mut text = format!("stable {shown}");
            if flags & formula_flags::HAS_BOTTLE != 0 {
                text.push_str(" (bottled)");
            }
            versions.push(text);
        }
        if get("versions")
            .and_then(|versions| versions.get("head"))
            .is_some_and(|head| !head.is_null())
        {
            versions.push("HEAD".to_owned());
        }
        if outdated
            && let Some(rack) = &rack
            && !versions.is_empty()
        {
            let installed_version = rack
                .linked
                .clone()
                .or_else(|| rack.kegs.last().map(|keg| keg.version.clone()))
                .unwrap_or_default();
            versions[0] = format!("{installed_version} → {}", versions[0]);
        }
        let state = Lifecycle::from_record(&record);
        let mut title = if !installed {
            term::pretty_unmarked(name)
        } else if outdated {
            term::pretty_upgradable(name)
        } else {
            term::pretty_installed(name)
        };
        title.push_str(&term::lifecycle_suffix(state.deprecated, state.disabled));
        // Only the name is the headline; the versions follow it unstyled.
        let mut heading = format!("{}: {}", term::oh1_title(&title), versions.join(", "));
        if get("keg_only") == Some(&Value::Bool(true)) {
            heading.push_str(" [keg-only]");
        }
        let mut lines = vec![heading];
        if let Some(desc) = get("desc").and_then(Value::as_str) {
            lines.push(desc.to_owned());
        }
        if let Some(homepage) = get("homepage").and_then(Value::as_str) {
            lines.push(term::url(homepage));
        }
        if let Some(message) = lifecycle_message(&record, &state, FORMULA_REASONS) {
            lines.push(message);
        }
        let list = |key: &str| -> Vec<String> {
            get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        let aliases = list("aliases");
        if !aliases.is_empty() {
            lines.push(format!("Aliases: {}", aliases.join(", ")));
        }
        let oldnames = list("oldnames");
        if !oldnames.is_empty() {
            lines.push(format!("Old Names: {}", oldnames.join(", ")));
        }
        let mut conflicts = Vec::new();
        let mut installed_conflicts = Vec::new();
        let reasons = get("conflicts_with_reasons")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (position, conflict) in list("conflicts_with").iter().enumerate() {
            let resolved = index
                .resolve_formula(conflict)
                .map(|other| index.formula_name(other).to_owned());
            if resolved.as_deref() == Some(name) {
                continue;
            }
            let shown = resolved.clone().unwrap_or_else(|| conflict.clone());
            let line = match reasons.get(position).and_then(Value::as_str) {
                Some(reason) => format!("{shown} (because {reason})"),
                None => shown,
            };
            if resolved.is_some_and(|other| installed::rack_installed(&paths, &other)) {
                installed_conflicts.push(line.clone());
            }
            conflicts.push(line);
        }
        conflicts.sort();
        installed_conflicts.sort();
        if !installed_conflicts.is_empty() {
            lines.push(format!(
                "Conflicts with installed:\n  {}",
                installed_conflicts.join("\n  ")
            ));
        } else if !conflicts.is_empty() {
            lines.push(format!("Conflicts with:\n  {}", conflicts.join("\n  ")));
        }
        match &rack {
            Some(rack) => lines.push(
                if rack.on_request() {
                    "Installed (on request)"
                } else {
                    "Installed (as dependency)"
                }
                .to_owned(),
            ),
            None => lines.push("Not installed".to_owned()),
        }
        let source = get("ruby_source_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        lines.push(format!(
            "From: {}",
            term::url(&format!(
                "https://github.com/Homebrew/homebrew-core/blob/HEAD/{source}"
            ))
        ));
        if let Some(license) = get("license").and_then(Value::as_str) {
            lines.push(format!("License: {license}"));
        }
        if term::stdout_is_tty()
            && let Some(rack) = &rack
            && let Some(pinned) = &rack.pinned
        {
            lines.push(format!("Pinned: {pinned}"));
        }
        if let Some(section) = versions_section(&formula_rows(index, &paths, id, &record)) {
            lines.push(section);
        }
        writeln!(out, "{}", lines.join("\n"))?;

        // Dependencies.
        let deps: Vec<(String, DepTags)> = index
            .formula_deps(id)
            .map(|edge| (edge.name.to_owned(), edge.tags))
            .collect();
        let kegs_from_source = rack.as_ref().is_some_and(|rack| {
            rack.kegs.iter().any(|keg| {
                keg.receipt()
                    .is_some_and(|receipt| receipt.poured_from_bottle != Some(true))
            })
        });
        let installs_from_source =
            !installed && flags & formula_flags::HAS_BOTTLE == 0 && stable.is_some();
        let tab_deps: Option<Vec<String>> = rack
            .as_ref()
            .and_then(|rack| rack.kegs.last().and_then(|keg| keg.receipt()))
            .and_then(|receipt| receipt.runtime_dependencies)
            .map(|deps| deps.into_iter().map(|dep| dep.full_name).collect());
        let mut dep_lines = Vec::new();
        for kind in ["build", "required", "recommended", "optional"] {
            if kind == "build" && !kegs_from_source && !installs_from_source {
                continue;
            }
            let mut names: Vec<&str> = Vec::new();
            for (dep, tags) in &deps {
                let wanted = match kind {
                    "build" => tags.has(DepTags::BUILD),
                    "required" => {
                        !tags.has(DepTags::BUILD)
                            && !tags.has(DepTags::TEST)
                            && !tags.has(DepTags::OPTIONAL)
                            && !tags.has(DepTags::RECOMMENDED)
                    }
                    "recommended" => tags.has(DepTags::RECOMMENDED),
                    _ => tags.has(DepTags::OPTIONAL),
                };
                if wanted && !names.contains(&dep.as_str()) {
                    names.push(dep);
                }
            }
            if names.is_empty() {
                continue;
            }
            let mark = installed && (kind == "build" || kind == "required");
            let shown: Vec<String> = names
                .iter()
                .map(|dep| {
                    if installed::rack_installed(&paths, dep) {
                        term::pretty_installed(dep)
                    } else if mark {
                        term::pretty_uninstalled(dep)
                    } else {
                        (*dep).to_owned()
                    }
                })
                .collect();
            let mut title = kind.to_owned();
            title[..1].make_ascii_uppercase();
            dep_lines.push(format!("{title} ({}): {}", names.len(), shown.join(", ")));
        }
        let runtime: Option<Vec<String>> = if outdated {
            Some(
                ferment_core::query::deps::recursive(
                    index,
                    id,
                    ferment_core::query::deps::Includes::default(),
                )
                .into_iter()
                .map(|dep| dep.name)
                .collect(),
            )
        } else {
            tab_deps
        };
        if let Some(runtime) = runtime.filter(|runtime| !runtime.is_empty()) {
            let count = runtime
                .iter()
                .filter(|dep| installed::rack_installed(&paths, dep))
                .count();
            let missing = runtime.len() - count;
            let status = if missing == 0 {
                format!("all installed {}", term::success_mark())
            } else if outdated {
                format!(
                    "{count} installed {}, {missing} not installed",
                    term::success_mark()
                )
            } else {
                format!(
                    "{count} installed {}, {missing} missing {}",
                    term::success_mark(),
                    term::error_mark()
                )
            };
            dep_lines.push(format!("Recursive Runtime ({}): {status}", runtime.len()));
        }
        if !dep_lines.is_empty() {
            writeln!(
                out,
                "{}\n{}",
                term::ohai_title("Dependencies"),
                dep_lines.join("\n")
            )?;
        }

        // Requirements (formula requirements are rare; brew prints them by type).
        let requirements = get("requirements")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut required = Vec::new();
        let mut build = Vec::new();
        for requirement in requirements.iter().filter(|requirement| {
            requirement
                .get("specs")
                .and_then(Value::as_array)
                .is_some_and(|specs| specs.iter().any(|spec| spec == "stable"))
        }) {
            let req_name = requirement
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = requirement.get("version").and_then(Value::as_str);
            let text = match (req_name, version) {
                ("macos", None) => "macOS".to_owned(),
                ("macos", Some(version)) => format!("macOS >= {version} (or Linux)"),
                ("maximum_macos", Some(version)) => format!("macOS <= {version} (or Linux)"),
                ("linux", _) => "Linux".to_owned(),
                ("xcode", None) => "Xcode (on macOS)".to_owned(),
                ("xcode", Some(version)) => format!("Xcode >= {version} (on macOS)"),
                ("arch", Some(arch)) => format!("{arch} architecture"),
                (other, _) => other.to_owned(),
            };
            let contexts = requirement
                .get("contexts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if contexts.iter().any(|context| context == "build") {
                build.push(text);
            } else {
                required.push(text);
            }
        }
        let satisfied = |text: &String| {
            let met = match text.as_str() {
                "Linux" => !config.platform.is_macos(),
                "Xcode (on macOS)" => std::path::Path::new("/Applications/Xcode.app").is_dir(),
                _ => config.platform.is_macos(),
            };
            if met {
                term::pretty_installed(text)
            } else {
                term::pretty_uninstalled(text)
            }
        };
        let build: Vec<String> = build.iter().map(satisfied).collect();
        let required: Vec<String> = required.iter().map(satisfied).collect();
        let mut requirement_lines = Vec::new();
        if !build.is_empty() {
            requirement_lines.push(format!("Build: {}", build.join(", ")));
        }
        if !required.is_empty() {
            requirement_lines.push(format!("Required: {}", required.join(", ")));
        }
        if !requirement_lines.is_empty() {
            writeln!(
                out,
                "{}\n{}",
                term::ohai_title("Requirements"),
                requirement_lines.join("\n")
            )?;
        }
        if get("versions")
            .and_then(|versions| versions.get("head"))
            .is_some_and(|head| !head.is_null())
        {
            writeln!(
                out,
                "{}\n--HEAD\n\tInstall HEAD version",
                term::ohai_title("Options")
            )?;
        }

        // Caveats.
        let mut caveats = Vec::new();
        if let Some(text) = record.get("caveats").and_then(Value::as_str) {
            let expanded = ferment_core::api::expand_placeholders(text, &paths);
            caveats.push(format!("{}\n", expanded.trim_end_matches('\n')));
        }
        let keg_only = get("keg_only") == Some(&Value::Bool(true));
        let linked = rack.as_ref().is_some_and(|rack| rack.linked.is_some());
        if keg_only
            && !linked
            && let Some(args) = record.get("keg_only_args").and_then(Value::as_array)
        {
            caveats.push(keg_only_text(
                name,
                &paths.prefix.display().to_string(),
                args,
            ));
        }
        if let Some(service) = service_caveats(&json, name) {
            caveats.push(service);
        }
        let caveats = caveats.join("\n");
        if !caveats.is_empty() {
            write!(out, "{}\n{caveats}", term::ohai_title("Caveats"))?;
            if !caveats.ends_with('\n') {
                writeln!(out)?;
            }
        }
        Ok(())
    }

    fn cask_info(ctx: &mut Ctx, id: CaskId, out: &mut dyn std::io::Write) -> Result<()> {
        let config = ctx.config.clone();
        let paths = config.paths.clone();
        let index = ctx.index()?;
        let token = index.cask_token(id);
        let record: Value = serde_json::from_slice(&index.cask_json(id)?)?;
        let json = json::cask(&config, index, id)?;
        let get = |key: &str| json.get(key);
        let installed = InstalledCask::read(&paths, token);
        let outdated = get("outdated") == Some(&Value::Bool(true));
        let state = Lifecycle::from_record(&record);
        let mut name = match &installed {
            None => term::pretty_unmarked(token),
            Some(_) if outdated => term::pretty_upgradable(token),
            Some(_) => term::pretty_installed(token),
        };
        name.push_str(&term::lifecycle_suffix(state.deprecated, state.disabled));
        let names: Vec<&str> = get("name")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut heading = term::oh1_title(&name);
        if !names.is_empty() {
            heading.push_str(&format!(" ({})", names.join(", ")));
        }
        let version = get("version").and_then(Value::as_str).unwrap_or("");
        let shown_version = match &installed {
            Some(cask) if outdated => format!("{} → {version}", cask.version),
            _ => version.to_owned(),
        };
        heading.push_str(&format!(": {shown_version}"));
        if get("auto_updates") == Some(&Value::Bool(true)) {
            heading.push_str(" (auto updates)");
        }
        let mut lines = vec![heading];
        if let Some(desc) = get("desc").and_then(Value::as_str) {
            lines.push(desc.to_owned());
        }
        if let Some(homepage) = get("homepage").and_then(Value::as_str) {
            lines.push(term::url(homepage));
        }
        if let Some(message) = lifecycle_message(&record, &state, CASK_REASONS) {
            lines.push(message);
        }
        lines.push(match &installed {
            None => "Not installed".to_owned(),
            Some(cask) => {
                let on_request = cask
                    .receipt(&paths)
                    .and_then(|receipt| {
                        receipt.get("installed_on_request").and_then(Value::as_bool)
                    })
                    .unwrap_or(false);
                if on_request {
                    "Installed (on request)"
                } else {
                    "Installed (as dependency)"
                }
                .to_owned()
            }
        });
        let source = get("ruby_source_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        lines.push(format!(
            "From: {}",
            term::url(&format!(
                "https://github.com/Homebrew/homebrew-cask/blob/HEAD/{source}"
            ))
        ));
        if term::stdout_is_tty()
            && let Some(pinned) = installed.as_ref().and_then(|cask| cask.pinned.clone())
        {
            lines.push(format!("Pinned: {pinned}"));
        }
        // Installed Versions: this cask and its `@` siblings.
        let base = token.split('@').next().unwrap_or(token);
        let mut rows = Vec::new();
        for cask in installed::casks(&paths) {
            if cask.token != base && !cask.token.starts_with(&format!("{base}@")) {
                continue;
            }
            let staged = cask.staged_path(&paths);
            let size = if staged.exists() {
                format!(
                    "({})",
                    ferment_core::cellar::disk_size(installed::disk_usage(&staged).1)
                )
            } else {
                String::new()
            };
            let other_outdated = index.cask_id(&cask.token).is_some_and(|other| {
                ferment_core::outdated::cask(
                    index,
                    &cask,
                    other,
                    ferment_core::outdated::Greedy::default(),
                )
                .is_some()
            });
            let latest = index
                .cask_id(&cask.token)
                .map(|other| index.cask_version(other).to_owned())
                .unwrap_or_default();
            let mut version = cask.version.clone();
            if other_outdated && latest != version {
                version = format!("{version} → {latest}");
            }
            let name = if other_outdated {
                term::pretty_upgradable(&cask.token)
            } else {
                term::pretty_installed(&cask.token)
            };
            rows.push(Row {
                name,
                version,
                size,
                linked: false,
            });
        }
        if let Some(section) = versions_section(&rows) {
            lines.push(section);
        }
        writeln!(out, "{}", lines.join("\n"))?;

        let depends_on = get("depends_on").cloned().unwrap_or_default();
        let formula_deps: Vec<String> = depends_on
            .get("formula")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let cask_deps: Vec<String> = depends_on
            .get("cask")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if !formula_deps.is_empty() || !cask_deps.is_empty() {
            let mark = installed.is_some();
            let mut shown = Vec::new();
            for dep in &formula_deps {
                shown.push(if installed::rack_installed(&paths, dep) {
                    term::pretty_installed(dep)
                } else if mark {
                    term::pretty_uninstalled(dep)
                } else {
                    dep.clone()
                });
            }
            for dep in &cask_deps {
                let text = format!("{dep} (cask)");
                shown.push(if paths.caskroom.join(dep).is_dir() {
                    term::pretty_installed(&text)
                } else if mark {
                    term::pretty_uninstalled(&text)
                } else {
                    text
                });
            }
            writeln!(
                out,
                "{}\nRequired ({}): {}",
                term::ohai_title("Dependencies"),
                shown.len(),
                shown.join(", ")
            )?;
        }
        let macos = depends_on.get("macos");
        let requirement = match macos.and_then(Value::as_object) {
            Some(map) if map.is_empty() => Some("macOS".to_owned()),
            Some(map) => map.iter().next().map(|(operator, versions)| {
                let versions: Vec<&str> = versions
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                format!("macOS {operator} {}", versions.join(", "))
            }),
            None => None,
        };
        if let Some(requirement) = requirement {
            // brew marks a requirement this machine meets.
            let shown = if config.platform.is_macos() {
                term::pretty_installed(&requirement)
            } else {
                requirement
            };
            writeln!(
                out,
                "{}\nRequired: {shown}",
                term::ohai_title("Requirements")
            )?;
        }
        let languages: Vec<&str> = get("languages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !languages.is_empty() {
            writeln!(
                out,
                "{}\n{}",
                term::ohai_title("Languages"),
                languages.join(", ")
            )?;
        }
        // Artifacts grouped like brew's `artifact_info`.
        let mut groups: Vec<(&str, Vec<String>)> =
            ["Apps", "Fonts", "Manpages", "Plugins", "Artifacts"]
                .iter()
                .map(|title| (*title, Vec::new()))
                .collect();
        for artifact in get("artifacts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some((key, args)) = artifact
                .as_object()
                .and_then(|map| map.iter().find(|(key, _)| *key != "target"))
            else {
                continue;
            };
            let args = args.as_array().cloned().unwrap_or_default();
            let source = args
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let target = args
                .iter()
                .find_map(|value| value.get("target"))
                .and_then(Value::as_str);
            let summary = match target {
                Some(target) => format!("{source} -> {target}"),
                None => source.clone(),
            };
            let english = |key: &str| -> String {
                key.split('_')
                    .map(|word| {
                        let mut chars = word.chars();
                        chars
                            .next()
                            .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let (group, detail) = match key.as_str() {
                "app" | "app_image" => ("Apps", summary),
                "font" => ("Fonts", summary),
                "manpage" => ("Manpages", summary),
                "audio_unit_plugin" | "colorpicker" | "internet_plugin" | "qlplugin"
                | "vst_plugin" | "vst3_plugin" => {
                    ("Plugins", format!("{summary} ({})", english(key)))
                }
                "binary"
                | "command_wrapper"
                | "uninstall"
                | "zap"
                | "preflight"
                | "postflight"
                | "uninstall_preflight"
                | "uninstall_postflight"
                | "preflight_steps"
                | "postflight_steps"
                | "uninstall_preflight_steps"
                | "uninstall_postflight_steps" => continue,
                "generate_completions_from_executable" => {
                    let commands: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                    let options = args
                        .iter()
                        .find(|value| value.is_object())
                        .cloned()
                        .unwrap_or_default();
                    let base_name = options
                        .get("base_name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            commands
                                .first()
                                .map(|command| {
                                    command.rsplit('/').next().unwrap_or(command).to_owned()
                                })
                                .unwrap_or_default()
                        });
                    let shells: Vec<&str> = options
                        .get("shells")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    let shells = if shells.is_empty() {
                        vec!["bash", "zsh", "fish", "pwsh"]
                    } else {
                        shells
                    };
                    (
                        "Artifacts",
                        format!(
                            "{} (base_name: {base_name}, shells: {}) (Generated Completion)",
                            commands.join(" "),
                            shells.join(", ")
                        ),
                    )
                }
                "pkg" => ("Artifacts", format!("{source} (Pkg)")),
                other => ("Artifacts", format!("{summary} ({})", english(other))),
            };
            if let Some((_, list)) = groups.iter_mut().find(|(title, _)| *title == group) {
                list.push(detail);
            }
        }
        for (title, list) in groups {
            if !list.is_empty() {
                writeln!(out, "{}\n{}", term::ohai_title(title), list.join("\n"))?;
            }
        }
        if let Some(caveats) = get("caveats").and_then(Value::as_str) {
            write!(out, "{}\n{caveats}", term::ohai_title("Caveats"))?;
            if !caveats.ends_with('\n') {
                writeln!(out)?;
            }
        }
        Ok(())
    }

    /// `info --installed` without `--json`: a short summary per package.
    fn summary(ctx: &mut Ctx, only: Only, out: &mut dyn std::io::Write) -> Result<u8> {
        let paths = ctx.config.paths.clone();
        let index = ctx.index()?;
        let mut first = true;
        if only.formulae() {
            for rack in installed::racks(&paths) {
                if !first {
                    writeln!(out)?;
                }
                first = false;
                let full = rack.full_name();
                let desc = match (rack.tap(), index.formula_id(&rack.name)) {
                    (None, Some(id)) => index.formula_desc(id).to_owned(),
                    _ => String::new(),
                };
                let title = if desc.is_empty() {
                    term::pretty_installed(&full)
                } else {
                    format!("{}: {desc}", term::pretty_installed(&full))
                };
                writeln!(out, "{}", term::oh1_title(&title))?;
                let source = rack
                    .tap()
                    .map_or_else(|| "homebrew/core".to_owned(), str::to_owned);
                writeln!(out, "Formula from {source}")?;
                let versions: Vec<&str> =
                    rack.kegs.iter().map(|keg| keg.version.as_str()).collect();
                let reason = match rack
                    .receipt()
                    .and_then(|receipt| receipt.installed_on_request)
                {
                    Some(true) => " (on request)",
                    Some(false) => " (dependency)",
                    None => "",
                };
                writeln!(out, "Installed: {}{reason}", versions.join(", "))?;
            }
        }
        if only.casks() {
            for cask in installed::casks(&paths) {
                if !first {
                    writeln!(out)?;
                }
                first = false;
                let (desc, names) = match index.cask_id(&cask.token).map(|id| index.cask_record(id))
                {
                    Some(Ok(record)) => (record.desc.unwrap_or_default(), record.names.join(", ")),
                    _ => (String::new(), String::new()),
                };
                let mut title = term::pretty_installed(&cask.token);
                if !desc.is_empty() {
                    title.push_str(&if names.is_empty() {
                        format!(": {desc}")
                    } else {
                        format!(": ({names}) {desc}")
                    });
                }
                writeln!(out, "{}", term::oh1_title(&title))?;
                let receipt = cask.receipt(&paths);
                let source = receipt
                    .as_ref()
                    .and_then(|receipt| {
                        receipt
                            .pointer("/source/tap")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "homebrew/cask".to_owned());
                writeln!(out, "Cask from {source}")?;
                let reason = match receipt
                    .as_ref()
                    .and_then(|receipt| receipt.get("installed_on_request"))
                    .and_then(Value::as_bool)
                {
                    Some(true) => " (on request)",
                    Some(false) => " (dependency)",
                    None => "",
                };
                writeln!(out, "Installed: {}{reason}", cask.version)?;
            }
        }
        Ok(0)
    }

    /// `info user/repo/name`: brew's main lines for a tap formula or cask.
    fn tap_info(ctx: &mut Ctx, full: &str, only: Only, out: &mut dyn std::io::Write) -> Result<()> {
        let config = ctx.config.clone();
        let (object, kind) = match super::tap_package(&config, full, only)? {
            super::TapPackage::Formula(formula) => {
                (json::tap_formula(&config, &formula), "formula")
            }
            super::TapPackage::Cask(object) => (object, "cask"),
        };
        let text = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or("");
        let list = |value: Option<&Value>| -> Vec<String> {
            value
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        if kind == "formula" {
            let mut flags = Vec::new();
            if object.pointer("/versions/bottle") == Some(&Value::Bool(true)) {
                flags.push("bottled");
            }
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" ({})", flags.join(", "))
            };
            let head = if object
                .pointer("/versions/head")
                .is_some_and(|v| !v.is_null())
            {
                ", HEAD"
            } else {
                ""
            };
            writeln!(
                out,
                "{}",
                term::ohai_title(&format!(
                    "{}: stable {}{flags}{head}",
                    text("full_name"),
                    object
                        .pointer("/versions/stable")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ))
            )?;
        } else {
            writeln!(
                out,
                "{}",
                term::ohai_title(&format!("{}: {}", text("full_token"), text("version")))
            )?;
            let names = list(object.get("name"));
            if !names.is_empty() {
                writeln!(out, "{}", names.join(", "))?;
            }
        }
        for line in [text("desc"), text("homepage")] {
            if !line.is_empty() {
                writeln!(out, "{line}")?;
            }
        }
        let paths = &config.paths;
        if kind == "formula" {
            let kegs = object
                .get("installed")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if kegs.is_empty() {
                writeln!(out, "Not installed")?;
            } else {
                writeln!(out, "Installed")?;
                let linked = object.get("linked_keg").and_then(Value::as_str);
                for keg in &kegs {
                    let version = keg.get("version").and_then(Value::as_str).unwrap_or("");
                    let path = paths.cellar.join(text("name")).join(version);
                    let mark = if Some(version) == linked { " *" } else { "" };
                    writeln!(out, "{} ({}){mark}", path.display(), installed::abv(&path))?;
                }
            }
        } else if let Some(version) = object.get("installed").and_then(Value::as_str) {
            writeln!(out, "Installed")?;
            writeln!(
                out,
                "{}",
                paths.caskroom.join(text("token")).join(version).display()
            )?;
        } else {
            writeln!(out, "Not installed")?;
        }
        let (tap, _) =
            ferment_core::tap::split_full_name(full).unwrap_or_else(|| unreachable!("tap name"));
        let source = text("ruby_source_path");
        let from = if kind == "cask" && source.is_empty() {
            String::new()
        } else if tap.remote().starts_with("https://github.com/") {
            format!(
                "{}/blob/HEAD/{source}",
                tap.remote().trim_end_matches(".git")
            )
        } else {
            tap.path(paths).join(source).display().to_string()
        };
        if !from.is_empty() {
            writeln!(out, "From: {from}")?;
        }
        if kind == "formula" {
            if !text("license").is_empty() {
                writeln!(out, "License: {}", text("license"))?;
            }
            let build = list(object.get("build_dependencies"));
            let required = list(object.get("dependencies"));
            if !build.is_empty() || !required.is_empty() {
                writeln!(out, "{}", term::ohai_title("Dependencies"))?;
                if !build.is_empty() {
                    writeln!(out, "Build: {}", build.join(", "))?;
                }
                if !required.is_empty() {
                    writeln!(out, "Required: {}", required.join(", "))?;
                }
            }
        }
        if !text("caveats").is_empty() {
            writeln!(out, "{}", term::ohai_title("Caveats"))?;
            writeln!(
                out,
                "{}",
                ferment_core::api::expand_placeholders(text("caveats"), paths).trim_end()
            )?;
        }
        Ok(())
    }

    pub fn print(ctx: &mut Ctx, named: &[String], installed_flag: bool, only: Only) -> Result<u8> {
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        if installed_flag {
            let code = summary(ctx, only, &mut out)?;
            out.flush()?;
            return Ok(code);
        }
        if named.is_empty() {
            let paths = ctx.config.paths.clone();
            if !paths.cellar.exists() {
                return Ok(0);
            }
            let count = installed::racks(&paths).len();
            let kegs = if count == 1 {
                "1 keg".to_owned()
            } else {
                format!("{count} kegs")
            };
            writeln!(out, "{kegs}, {}", installed::abv(&paths.cellar))?;
            out.flush()?;
            return Ok(0);
        }
        let paths = ctx.config.paths.clone();
        let mut failed = false;
        let mut seen: Vec<Package> = Vec::new();
        for (position, name) in named.iter().enumerate() {
            if super::is_tap_name(name) {
                if position > 0 {
                    writeln!(out)?;
                }
                if let Err(error) = tap_info(ctx, name, only, &mut out) {
                    out.flush()?;
                    let brew = super::super::real_brew(&ctx.config);
                    match (error.downcast::<ferment_core::tap::NeedsBrew>(), brew) {
                        // Ruby outside ferment's subset: brew of the same prefix evaluates it.
                        (Ok(needs), Some(brew)) => {
                            let status = std::process::Command::new(brew)
                                .args(["info", &needs.full_name])
                                .status()?;
                            failed |= !status.success();
                        }
                        (Ok(needs), None) => {
                            ferment_core::ui::error(&format!("{needs}"));
                            failed = true;
                        }
                        (Err(error), _) => {
                            ferment_core::ui::error(&format!("{error:#}"));
                            failed = true;
                        }
                    }
                }
                continue;
            }
            let resolved = {
                let index = ctx.index()?;
                names::resolve(index, &paths, name, only)
            };
            if position > 0 {
                writeln!(out)?;
            }
            match resolved {
                Ok(package) if seen.contains(&package) => {}
                Ok(package) => {
                    seen.push(package.clone());
                    match package {
                        Package::Formula(id) => formula_info(ctx, id, &mut out)?,
                        Package::Cask(id) => cask_info(ctx, id, &mut out)?,
                        Package::Installed { full_name, .. } => {
                            if let Err(error) = tap_info(ctx, &full_name, only, &mut out) {
                                out.flush()?;
                                ferment_core::ui::error(&format!("{error:#}"));
                                failed = true;
                            }
                        }
                    }
                }
                Err(message) => {
                    // A short name that only a tapped third-party tap has.
                    if let [full] = ferment_core::tap::find_in_taps(&paths, name).as_slice() {
                        if let Err(error) = tap_info(ctx, full, only, &mut out) {
                            out.flush()?;
                            ferment_core::ui::error(&format!("{error:#}"));
                            failed = true;
                        }
                        continue;
                    }
                    out.flush()?;
                    ferment_core::ui::error(&message);
                    failed = true;
                }
            }
        }
        out.flush()?;
        Ok(u8::from(failed))
    }
}

pub fn info(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let bare_json = args.flag(&["--json"]);
    let json = args
        .value("--json")
        .or_else(|| bare_json.then(|| "v1".to_owned()));
    let installed_flag = args.flag(&["--installed"]);
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    args.flag(&["--eval-all"]);
    for unsupported in [
        "--analytics",
        "--github",
        "--github-packages-downloads",
        "--fetch-manifest",
        "--variations",
        "--sizes",
    ] {
        if args.flag(&[unsupported]) {
            bail!(
                "`fm info {unsupported}` is not supported yet. Run `brew info {unsupported}` for that view"
            );
        }
    }
    for unsupported in ["--days", "--category"] {
        if args.value(unsupported).is_some() {
            bail!(
                "`fm info {unsupported}` needs `--analytics`, which ferment does not support. Run `brew info --analytics {unsupported}=VALUE`"
            );
        }
    }
    let named = args.named()?;
    match json.as_deref() {
        Some(version) => print_json(ctx, version, &named, installed_flag, only),
        None => human::print(ctx, &named, installed_flag, only),
    }
}

/// `user/repo/name` of a third-party tap (not homebrew/core or homebrew/cask).
fn is_tap_name(name: &str) -> bool {
    ferment_core::tap::split_full_name(name).is_some_and(|(tap, _)| !tap.is_official())
}

/// A package from a third-party tap, evaluated from its Ruby file.
enum TapPackage {
    Formula(Box<ferment_core::tap::TapFormula>),
    /// The cask's `info --json=v2` object.
    Cask(serde_json::Value),
}

/// Load `user/repo/name` as a formula, or as a cask when `--cask` is given
/// or the tap has only a cask of that name. Taps the repository if needed.
fn tap_package(
    config: &ferment_core::config::Config,
    full: &str,
    only: Only,
) -> Result<TapPackage> {
    let (tap, name) = ferment_core::tap::split_full_name(full)
        .ok_or_else(|| anyhow::anyhow!("{full} is not a tap package name. Use user/repo/name"))?;
    ferment_core::tap::tap(&config.paths, &tap, None, true)?;
    let cask = match only {
        Only::Cask => true,
        Only::Formula => false,
        _ => {
            ferment_core::tap::find_formula_file(&config.paths, &tap, &name).is_none()
                && ferment_core::tap::find_cask_file(&config.paths, &tap, &name).is_some()
        }
    };
    if cask {
        let (token, bytes) = ferment_core::tap::load_cask_json(config, full, true, false)?;
        let record = serde_json::from_slice(&bytes)?;
        return Ok(TapPackage::Cask(json::tap_cask(
            config, &tap, &token, record,
        )));
    }
    let formula = ferment_core::tap::load_formula(config, full, true)?;
    Ok(TapPackage::Formula(Box::new(formula)))
}

/// `info --json[=v1|v2]`.
fn print_json(
    ctx: &mut Ctx,
    version: &str,
    named: &[String],
    installed_flag: bool,
    only: Only,
) -> Result<u8> {
    if version != "v1" && version != "v2" {
        bail!(
            "Invalid usage: invalid JSON version: {version}. Use `--json=v2` (or `--json=v1` for formulae only)"
        );
    }
    if version == "v1" && only == Only::Cask {
        bail!(
            "Invalid usage: Cannot specify `--cask` when using `--json=v1`! Use `--json=v2` for casks"
        );
    }
    let config = ctx.config.clone();
    let paths = config.paths.clone();
    let index = ctx.index()?;
    let mut formulae: Vec<serde_json::Value> = Vec::new();
    let mut casks: Vec<serde_json::Value> = Vec::new();
    if named.is_empty() && !installed_flag {
        if only.formulae() {
            for id in 0..index.formula_count() {
                formulae.push(json::formula(&config, index, id)?);
            }
        }
        if only.casks() && version == "v2" {
            for id in 0..index.cask_count() {
                casks.push(json::cask(&config, index, id)?);
            }
        }
    } else if installed_flag && named.is_empty() {
        if only.formulae() {
            for rack in installed::racks(&paths) {
                match (rack.tap(), index.formula_id(&rack.name)) {
                    (None, Some(id)) => formulae.push(json::formula(&config, index, id)?),
                    _ => formulae.push(
                        ferment_core::tap::load_formula(&config, &rack.full_name(), true)
                            .map(|formula| json::tap_formula(&config, &formula))
                            .unwrap_or_else(|_| json::installed_tap_formula(&rack)),
                    ),
                }
            }
        }
        if only.casks() && version == "v2" {
            for cask in installed::casks(&paths) {
                if let Some(id) = index.cask_id(&cask.token) {
                    casks.push(json::cask(&config, index, id)?);
                }
            }
        }
    } else {
        let only = if version == "v1" { Only::Formula } else { only };
        for name in named {
            if is_tap_name(name) {
                match tap_package(&config, name, only) {
                    Ok(TapPackage::Formula(formula)) => {
                        formulae.push(json::tap_formula(&config, &formula));
                    }
                    Ok(TapPackage::Cask(object)) => casks.push(object),
                    Err(error) => {
                        // Ruby outside ferment's subset: brew of the same prefix evaluates it.
                        let needs = error.downcast::<ferment_core::tap::NeedsBrew>()?;
                        let Some(brew) = super::real_brew(&config) else {
                            return Err(anyhow::Error::new(needs));
                        };
                        let output = std::process::Command::new(&brew)
                            .args(["info", "--json=v2", &needs.full_name])
                            .stderr(std::process::Stdio::inherit())
                            .output()?;
                        if !output.status.success() {
                            bail!(
                                "`brew info --json=v2 {}` failed ({})",
                                needs.full_name,
                                output.status
                            );
                        }
                        let document: serde_json::Value = serde_json::from_slice(&output.stdout)?;
                        for (key, list) in [("formulae", &mut formulae), ("casks", &mut casks)] {
                            list.extend(document[key].as_array().cloned().unwrap_or_default());
                        }
                    }
                }
                continue;
            }
            let resolved = match names::resolve(index, &paths, name, only) {
                Ok(package) => package,
                Err(message) => match ferment_core::tap::find_in_taps(&paths, name).as_slice() {
                    [full] => {
                        let formula = ferment_core::tap::load_formula(&config, full, true)?;
                        formulae.push(json::tap_formula(&config, &formula));
                        continue;
                    }
                    _ => bail!(message),
                },
            };
            match resolved {
                Package::Formula(id) => formulae.push(json::formula(&config, index, id)?),
                Package::Cask(id) => casks.push(json::cask(&config, index, id)?),
                Package::Installed { name, full_name } => {
                    match ferment_core::tap::load_formula(&config, &full_name, true) {
                        Ok(formula) => formulae.push(json::tap_formula(&config, &formula)),
                        Err(_) => {
                            if let Some(rack) = Rack::read(&paths, &name) {
                                formulae.push(json::installed_tap_formula(&rack));
                            }
                        }
                    }
                }
            }
        }
    }
    let document = if version == "v1" {
        serde_json::Value::Array(formulae)
    } else {
        serde_json::json!({ "formulae": formulae, "casks": casks })
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &document)?;
    writeln!(out)?;
    out.flush()?;
    Ok(0)
}

pub fn desc(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let search_flag = args.flag(&["--search", "-s"]);
    let name_flag = args.flag(&["--name", "-n"]);
    let description_flag = args.flag(&["--description"]);
    // `-d` is also brew's global `--debug`; inside `desc` it means `--description`.
    let short_d = std::env::args().skip(1).any(|arg| arg == "-d");
    let description_flag = description_flag || short_d;
    args.flag(&["--eval-all"]);
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula or cask argument. Run `fm desc NAME` or `fm desc --search TEXT`"
        );
    }
    if [search_flag, name_flag, description_flag]
        .iter()
        .filter(|on| **on)
        .count()
        > 1
    {
        bail!(
            "Options --search, --name and --description are mutually exclusive. Pass only one of them"
        );
    }
    let field = if search_flag {
        Some(Field::Either)
    } else if name_flag {
        Some(Field::Name)
    } else if description_flag {
        Some(Field::Description)
    } else {
        None
    };
    if let Some(field) = field {
        let query = Query::parse(&named.join(" "))?;
        search::search_descriptions(ctx, &query, field, only, false)?;
        return Ok(0);
    }
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let mut lines: Vec<(String, String)> = Vec::new();
    for name in &named {
        match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
            Package::Formula(id) => {
                let desc = index.formula_desc(id);
                lines.push((index.formula_name(id).to_owned(), desc.to_owned()));
            }
            Package::Cask(id) => {
                let record = index.cask_record(id)?;
                let Some(desc) = record.desc.filter(|desc| !desc.is_empty()) else {
                    continue;
                };
                let names = record.names.join(", ");
                let text = if names.is_empty() {
                    desc
                } else {
                    format!("({names}) {desc}")
                };
                lines.push((index.cask_token(id).to_owned(), text));
            }
            Package::Installed { full_name, .. } => bail!(
                "{full_name} is a third-party tap formula and ferment cannot read tap formula files yet. Run `brew desc {full_name}` instead"
            ),
        }
    }
    lines.sort();
    lines.dedup();
    let mut out = std::io::stdout().lock();
    for (name, desc) in lines {
        writeln!(out, "{name}: {desc}")?;
    }
    Ok(0)
}

pub fn home(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    let named = args.named()?;
    let mut targets: Vec<(String, String)> = Vec::new();
    if named.is_empty() {
        targets.push(("Homebrew".to_owned(), "https://brew.sh".to_owned()));
    } else {
        let paths = ctx.config.paths.clone();
        let index = ctx.index()?;
        for name in &named {
            match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => {
                    let record = index.formula_record(id)?;
                    let homepage = record.homepage.unwrap_or_default();
                    targets.push((index.formula_name(id).to_owned(), homepage));
                }
                Package::Cask(id) => {
                    let record = index.cask_record(id)?;
                    targets.push((
                        index.cask_token(id).to_owned(),
                        record.homepage.unwrap_or_default(),
                    ));
                }
                Package::Installed { full_name, .. } => bail!(
                    "{full_name} is a third-party tap formula and ferment cannot read tap formula files yet. Run `brew home {full_name}` instead"
                ),
            }
        }
    }
    let browser = std::env::var("HOMEBREW_BROWSER")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "open".to_owned()
            } else {
                "xdg-open".to_owned()
            }
        });
    let mut out = std::io::stdout().lock();
    for (name, homepage) in &targets {
        if named.is_empty() {
            writeln!(out, "Opening {name} homepage")?;
        } else {
            writeln!(out, "Opening homepage for {name}")?;
        }
        out.flush()?;
        let status = std::process::Command::new(&browser)
            .arg(homepage)
            .status()
            .with_context(|| {
                format!(
                    "run `{browser} {homepage}`. Set HOMEBREW_BROWSER to a program that opens URLs"
                )
            })?;
        if !status.success() {
            bail!(
                "`{browser} {homepage}` failed with {status}. Set HOMEBREW_BROWSER to a program that opens URLs"
            );
        }
    }
    Ok(0)
}
