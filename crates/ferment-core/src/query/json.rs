//! brew-compatible `info --json=v2` objects, built from the internal API
//! records and the installed kegs, with brew's key order (`Formula#to_hash`,
//! `Cask#to_h`).

use super::installed::{InstalledCask, Rack};
use crate::config::{Config, Paths};
use crate::index::{FormulaId, Index};
use serde_json::{Map, Value, json};

/// Decode an API string: `":sym"` is a symbol (returned without the colon),
/// `"\\x"` is the literal `x`.
fn unsymbol(text: &str) -> &str {
    text.strip_prefix(':').or_else(|| text.strip_prefix('\\')).unwrap_or(text)
}

/// Decode every string and key of an API value (symbols lose their colon).
fn decode(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(unsymbol(text).to_owned()),
        Value::Array(items) => Value::Array(items.iter().map(decode).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, value)| (unsymbol(key).to_owned(), decode(value))).collect()),
        other => other.clone(),
    }
}

/// Replace `$HOMEBREW_PREFIX`, `$HOMEBREW_CELLAR` and `/$HOME` in every
/// string, as brew does when it loads a record.
fn expand(value: &Value, paths: &Paths) -> Value {
    match value {
        Value::String(text) => Value::String(crate::api::expand_placeholders(text, paths)),
        Value::Array(items) => Value::Array(items.iter().map(|item| expand(item, paths)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, value)| (key.clone(), expand(value, paths))).collect()),
        other => other.clone(),
    }
}

/// brew's `SPDX.license_expression_to_string`.
pub fn license_string(value: &Value, bracket: bool) -> String {
    match value {
        Value::String(text) => text.strip_prefix(':').map_or_else(
            || text.clone(),
            |symbol| format!("LicenseRef-Homebrew-{}", symbol.replace('_', "-")),
        ),
        Value::Object(map) if map.len() == 1 => {
            let (key, inner) = map.iter().next().expect("one entry");
            let (expressions, operator) = if key.starts_with(':') {
                let parts: Vec<String> = inner
                    .as_array()
                    .map(|items| items.iter().map(|item| license_string(item, true)).collect())
                    .unwrap_or_default();
                (parts, if key == ":any_of" { " OR " } else { " AND " })
            } else {
                let exception = inner.get(":with").and_then(Value::as_str).unwrap_or("");
                (vec![format!("{key} WITH {exception}")], " AND ")
            };
            let joined = expressions.join(operator);
            if bracket { format!("({joined})") } else { joined }
        }
        Value::Object(map) => map
            .iter()
            .map(|(key, inner)| {
                let single: Map<String, Value> = [(key.clone(), inner.clone())].into_iter().collect();
                license_string(&Value::Object(single), true)
            })
            .collect::<Vec<_>>()
            .join(" AND "),
        _ => String::new(),
    }
}

/// Today's date in local time, `YYYY-MM-DD`.
fn today() -> String {
    let zone = std::fs::read("/etc/localtime")
        .ok()
        .and_then(|data| jiff::tz::TimeZone::tzif("localtime", &data).ok())
        .unwrap_or(jiff::tz::TimeZone::UTC);
    zone.to_datetime(jiff::Timestamp::now()).date().to_string()
}

/// brew's deprecation and disable state (`DeprecateDisable::DSL`).
#[derive(Debug, Default, Clone)]
pub struct Lifecycle {
    pub deprecated: bool,
    pub deprecation_date: Option<String>,
    pub deprecation_reason: Option<String>,
    pub deprecation_replacement_formula: Option<String>,
    pub deprecation_replacement_cask: Option<String>,
    pub deprecate_args: Value,
    pub disabled: bool,
    pub disable_date: Option<String>,
    pub disable_reason: Option<String>,
    pub disable_replacement_formula: Option<String>,
    pub disable_replacement_cask: Option<String>,
    pub disable_args: Value,
}

impl Lifecycle {
    pub fn from_record(record: &Value) -> Lifecycle {
        let mut state = Lifecycle { deprecate_args: Value::Null, disable_args: Value::Null, ..Lifecycle::default() };
        let today = today();
        let field = |args: &Value, key: &str| args.get(key).and_then(Value::as_str).map(|text| unsymbol(text).to_owned());
        let stanza = |args: &Value| {
            json!({
                "date": field(args, ":date"),
                "because": field(args, ":because"),
                "replacement_formula": field(args, ":replacement_formula"),
                "replacement_cask": field(args, ":replacement_cask"),
            })
        };
        if let Some(args) = record.get("deprecate_args").filter(|args| args.is_object()) {
            state.deprecate_args = stanza(args);
            state.deprecation_date = field(args, ":date");
            if state.deprecation_date.as_deref().is_none_or(|date| date <= today.as_str()) {
                state.deprecated = true;
                state.deprecation_reason = field(args, ":because");
                state.deprecation_replacement_formula = field(args, ":replacement_formula");
                state.deprecation_replacement_cask = field(args, ":replacement_cask");
            }
        }
        if let Some(args) = record.get("disable_args").filter(|args| args.is_object()) {
            state.disable_args = stanza(args);
            state.disable_date = field(args, ":date");
            if state.disable_date.as_deref().is_some_and(|date| date > today.as_str()) {
                if state.deprecation_date.is_none() {
                    state.deprecated = true;
                    state.deprecation_reason = field(args, ":because");
                    state.deprecation_replacement_formula = field(args, ":replacement_formula");
                    state.deprecation_replacement_cask = field(args, ":replacement_cask");
                }
            } else {
                state.disabled = true;
                state.disable_reason = field(args, ":because");
                state.disable_replacement_formula = field(args, ":replacement_formula");
                state.disable_replacement_cask = field(args, ":replacement_cask");
            }
        }
        state
    }

    fn insert(&self, object: &mut Map<String, Value>) {
        object.insert("deprecated".into(), self.deprecated.into());
        object.insert("deprecation_date".into(), self.deprecation_date.clone().into());
        object.insert("deprecation_reason".into(), self.deprecation_reason.clone().into());
        object.insert("deprecation_replacement_formula".into(), self.deprecation_replacement_formula.clone().into());
        object.insert("deprecation_replacement_cask".into(), self.deprecation_replacement_cask.clone().into());
        object.insert("deprecate_args".into(), self.deprecate_args.clone());
        object.insert("disabled".into(), self.disabled.into());
        object.insert("disable_date".into(), self.disable_date.clone().into());
        object.insert("disable_reason".into(), self.disable_reason.clone().into());
        object.insert("disable_replacement_formula".into(), self.disable_replacement_formula.clone().into());
        object.insert("disable_replacement_cask".into(), self.disable_replacement_cask.clone().into());
        object.insert("disable_args".into(), self.disable_args.clone());
    }
}

/// A dependency entry of a record with its tags (`build`, `test`, ...) and,
/// for `uses_from_macos`, its bounds.
struct DeclaredDep {
    name: String,
    tags: Vec<String>,
    uses_from_macos: Option<Value>,
}

impl PartialEq for DeclaredDep {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.tags == other.tags && self.uses_from_macos == other.uses_from_macos
    }
}

/// A requirement such as `:macos` or `{":xcode": ["26.0", ":build"]}`.
#[derive(PartialEq)]
struct Requirement {
    name: String,
    version: Option<String>,
    contexts: Vec<String>,
}

fn macos_version_number(codename: &str) -> Option<String> {
    crate::config::MACOS_CODENAMES
        .iter()
        .find(|(_, name)| *name == codename)
        .map(|(version, _)| if *version >= 11 { version.to_string() } else { format!("10.{}", version + 5) })
}

/// Split `stable_dependencies`-style entries into dependencies and requirements.
fn declared(deps: Option<&Value>, uses_from_macos: Option<&Value>) -> (Vec<DeclaredDep>, Vec<Requirement>) {
    let mut out = Vec::new();
    let mut requirements = Vec::new();
    for entry in deps.and_then(Value::as_array).into_iter().flatten() {
        match entry {
            Value::String(name) if name.starts_with(':') => {
                requirements.push(Requirement { name: unsymbol(name).to_owned(), version: None, contexts: Vec::new() });
            }
            Value::String(name) => out.push(DeclaredDep { name: name.clone(), tags: Vec::new(), uses_from_macos: None }),
            Value::Object(map) => {
                let Some((name, tags)) = map.iter().next() else { continue };
                let mut list: Vec<String> = match tags {
                    Value::String(tag) => vec![tag.clone()],
                    Value::Array(items) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                    _ => Vec::new(),
                };
                if let Some(requirement) = name.strip_prefix(':') {
                    let mut version = None;
                    let mut contexts = Vec::new();
                    for item in list.drain(..) {
                        if let Some(symbol) = item.strip_prefix(':') {
                            match requirement {
                                "macos" | "maximum_macos" if version.is_none() => {
                                    version = macos_version_number(symbol).or_else(|| Some(symbol.to_owned()));
                                }
                                "arch" if version.is_none() => version = Some(symbol.to_owned()),
                                _ => contexts.push(symbol.to_owned()),
                            }
                        } else if version.is_none() {
                            version = Some(item);
                        }
                    }
                    requirements.push(Requirement { name: requirement.to_owned(), version, contexts });
                } else {
                    let tags = list.iter().map(|tag| unsymbol(tag).to_owned()).collect();
                    out.push(DeclaredDep { name: name.clone(), tags, uses_from_macos: None });
                }
            }
            _ => {}
        }
    }
    for entry in uses_from_macos.and_then(Value::as_array).into_iter().flatten() {
        let Some(items) = entry.as_array() else { continue };
        let mut name = None;
        let mut tags = Vec::new();
        let mut bounds = Map::new();
        for item in items {
            match item {
                Value::String(text) if name.is_none() => name = Some(text.clone()),
                Value::Object(map) => {
                    for (key, value) in map {
                        if let Some(bound) = key.strip_prefix(':') {
                            bounds.insert(bound.to_owned(), decode(value));
                        } else if name.is_none() {
                            name = Some(key.clone());
                            match value {
                                Value::String(tag) => tags.push(unsymbol(tag).to_owned()),
                                Value::Array(list) => {
                                    tags.extend(list.iter().filter_map(Value::as_str).map(|tag| unsymbol(tag).to_owned()));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(name) = name {
            out.push(DeclaredDep { name, tags, uses_from_macos: Some(Value::Object(bounds)) });
        }
    }
    (out, requirements)
}

fn dependency_keys(deps: &[DeclaredDep], object: &mut Map<String, Value>) {
    let names = |filter: &dyn Fn(&DeclaredDep) -> bool| -> Value {
        let mut list: Vec<String> = Vec::new();
        for dep in deps.iter().filter(|dep| dep.uses_from_macos.is_none()).filter(|dep| filter(dep)) {
            if !list.contains(&dep.name) {
                list.push(dep.name.clone());
            }
        }
        list.into()
    };
    let has = |dep: &DeclaredDep, tag: &str| dep.tags.iter().any(|known| known == tag);
    object.insert("build_dependencies".into(), names(&|dep| has(dep, "build")));
    object.insert(
        "dependencies".into(),
        names(&|dep| !has(dep, "optional") && !has(dep, "recommended") && !has(dep, "build") && !has(dep, "test")),
    );
    object.insert("test_dependencies".into(), names(&|dep| has(dep, "test")));
    object.insert("recommended_dependencies".into(), names(&|dep| has(dep, "recommended")));
    object.insert("optional_dependencies".into(), names(&|dep| has(dep, "optional")));
    object.insert("no_linkage_dependencies".into(), names(&|dep| has(dep, "no_linkage")));
    let mut seen: Vec<&DeclaredDep> = Vec::new();
    for dep in deps.iter().filter(|dep| dep.uses_from_macos.is_some()) {
        if !seen.contains(&dep) {
            seen.push(dep);
        }
    }
    let uses: Vec<Value> = seen
        .iter()
        .map(|dep| match dep.tags.as_slice() {
            [] => Value::String(dep.name.clone()),
            [one] => json!({ dep.name.clone(): one }),
            many => json!({ dep.name.clone(): many }),
        })
        .collect();
    object.insert("uses_from_macos".into(), uses.into());
    let bounds: Vec<Value> = seen.iter().map(|dep| dep.uses_from_macos.clone().unwrap_or_default()).collect();
    object.insert("uses_from_macos_bounds".into(), bounds.into());
}

/// `Formula/<shard>/<name>.rb`: `lib` for names starting with `lib`, else
/// the first character.
fn ruby_source_path(name: &str) -> String {
    let shard = if name.starts_with("lib") { "lib".to_owned() } else { name.chars().next().map(String::from).unwrap_or_default() };
    format!("Formula/{shard}/{name}.rb")
}

/// brew's `Homebrew::Service#to_hash` for a record's service fields.
fn service(record: &Value, paths: &Paths) -> Value {
    let run = match record.get("service_run_args").and_then(Value::as_array) {
        Some(args) if !args.is_empty() => match args.as_slice() {
            [Value::Array(argv)] => Value::Array(argv.clone()),
            [single] => single.clone(),
            many => Value::Array(many.to_vec()),
        },
        // `run macos: [...], linux: [...]` stays a hash, as brew prints it.
        _ => record.get("service_run_kwargs").filter(|kwargs| kwargs.is_object()).cloned().unwrap_or(Value::Null),
    };
    let mut values: Map<String, Value> = Map::new();
    for pair in record.get("service_args").and_then(Value::as_array).into_iter().flatten() {
        let Some([key, value]) = pair.as_array().map(Vec::as_slice) else { continue };
        let Some(key) = key.as_str() else { continue };
        values.insert(unsymbol(key).to_owned(), value.clone());
    }
    let name = record.get("service_name_args").filter(|names| names.is_object()).map(decode);
    if run.is_null() {
        return match name {
            Some(name) => json!({ "name": name }),
            None => Value::Null,
        };
    }
    let mut out = Map::new();
    if let Some(name) = name {
        out.insert("name".into(), name);
    }
    out.insert("run".into(), expand(&decode(&run), paths));
    let run_type = values.get("run_type").map_or_else(|| Value::String("immediate".into()), decode);
    out.insert("run_type".into(), run_type);
    for key in [
        "interval", "cron", "keep_alive", "launch_only_once", "require_root", "environment_variables", "working_dir",
        "root_dir", "input_path", "log_path", "error_log_path", "restart_delay", "throttle_interval", "stop_timeout",
        "nice", "process_type", "macos_legacy_timers", "sockets",
    ] {
        let Some(value) = values.get(key) else { continue };
        let value = match (key, value) {
            ("keep_alive", Value::Bool(always)) => json!({ "always": always }),
            ("sockets", Value::String(text)) => Value::String(text.clone()),
            _ => expand(&decode(value), paths),
        };
        let blank = match &value {
            Value::Null | Value::Bool(false) => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            Value::Number(_) => false,
            Value::Bool(true) => false,
        };
        if !blank {
            out.insert(key.into(), value);
        }
    }
    Value::Object(out)
}

/// The `installed` entries of a formula: one per keg, oldest first.
fn installed_kegs(rack: &Rack) -> Vec<Value> {
    rack.kegs
        .iter()
        .map(|keg| {
            let receipt: Value = std::fs::read(keg.receipt_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or(Value::Null);
            let sbom = keg.path.join("sbom.spdx.json");
            json!({
                "sbom": sbom.is_file().then(|| sbom.display().to_string()),
                "version": keg.version,
                "used_options": receipt.get("used_options").cloned().unwrap_or_else(|| json!([])),
                "built_as_bottle": receipt.get("built_as_bottle").cloned().unwrap_or(Value::Null),
                "poured_from_bottle": receipt.get("poured_from_bottle").cloned().unwrap_or(Value::Bool(false)),
                "time": receipt.get("time").cloned().unwrap_or(Value::Null),
                "runtime_dependencies": receipt.get("runtime_dependencies").cloned().unwrap_or(Value::Null),
                "installed_on_request": receipt.get("installed_on_request").cloned().unwrap_or(Value::Bool(false)),
            })
        })
        .collect()
}

/// brew's `Formula#to_hash` for a core formula.
pub fn formula(config: &Config, index: &Index, id: FormulaId) -> anyhow::Result<Value> {
    let paths = &config.paths;
    let bytes = index.formula_json(id)?;
    let record: Value = serde_json::from_slice(&bytes)?;
    let name = index.formula_name(id);
    let get = |key: &str| record.get(key);
    let strings = |key: &str| -> Value {
        get(key).and_then(Value::as_array).map_or_else(|| json!([]), |items| Value::Array(items.iter().map(decode).collect()))
    };
    let mut object = Map::new();
    object.insert("name".into(), name.into());
    object.insert("full_name".into(), name.into());
    object.insert("tap".into(), "homebrew/core".into());
    object.insert("oldnames".into(), strings("oldnames"));
    let mut aliases: Vec<String> =
        get("aliases").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    aliases.sort();
    object.insert("aliases".into(), aliases.into());
    object.insert("versioned_formulae".into(), strings("versioned_formulae"));
    object.insert("desc".into(), get("desc").cloned().unwrap_or(Value::Null));
    object.insert("license".into(), get("license").map_or(Value::Null, |license| license_string(license, false).into()));
    object.insert("homepage".into(), get("homepage").cloned().unwrap_or(Value::Null));
    let head_args = get("head_url_args").and_then(Value::as_array).filter(|args| !args.is_empty());
    let stable_args = get("stable_url_args").and_then(Value::as_array).filter(|args| !args.is_empty());
    let has_bottle = get("bottle_checksum").is_some();
    object.insert(
        "versions".into(),
        json!({
            "stable": get("stable_version"),
            "head": head_args.map(|_| "HEAD"),
            "bottle": has_bottle,
        }),
    );
    let spec = |args: &[Value], key: &str| args.get(1).and_then(|specs| specs.get(key)).cloned().unwrap_or(Value::Null);
    let using = |args: &[Value]| {
        args.get(1)
            .and_then(|specs| specs.get(":using"))
            .and_then(Value::as_str)
            .filter(|using| using.starts_with(':'))
            .map(|using| unsymbol(using).to_owned())
    };
    let mut urls = Map::new();
    if let Some(args) = stable_args {
        urls.insert(
            "stable".into(),
            json!({
                "url": args.first(),
                "tag": spec(args, ":tag"),
                "revision": spec(args, ":revision"),
                "using": using(args),
                "checksum": get("stable_checksum"),
            }),
        );
    }
    if let Some(args) = head_args {
        urls.insert("head".into(), json!({ "url": args.first(), "branch": spec(args, ":branch"), "using": using(args) }));
    }
    object.insert("urls".into(), Value::Object(urls));
    // Inline (`DATA`) patches cannot be loaded from the API, so brew lists none.
    let patches: Vec<Value> = get("stable_patches")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|patch| patch.get("data").is_none())
        .map(|patch| {
            let mut out = Map::new();
            out.insert("strip".into(), patch.get("strip").cloned().unwrap_or_else(|| "p1".into()));
            if let Some(url) = patch.get("url") {
                out.insert("url".into(), url.clone());
                out.insert("sha256".into(), patch.get("sha256").cloned().unwrap_or(Value::Null));
                for key in ["apply", "directory"] {
                    if let Some(value) = patch.get(key) {
                        out.insert(key.into(), value.clone());
                    }
                }
            } else if let Some(file) = patch.get("file") {
                out.insert("file".into(), file.clone());
            } else {
                out.insert("data".into(), true.into());
            }
            if let Some(resolves) = patch.get("resolves") {
                out.insert("resolves".into(), resolves.clone());
            }
            Value::Object(out)
        })
        .collect();
    object.insert("patches".into(), patches.into());
    object.insert("local_patch_checksums".into(), get("local_patch_checksums").cloned().unwrap_or_else(|| json!({})));
    object.insert("revision".into(), get("revision").cloned().unwrap_or_else(|| 0.into()));
    object.insert("version_scheme".into(), get("version_scheme").cloned().unwrap_or_else(|| 0.into()));
    object.insert("compatibility_version".into(), get("compatibility_version").cloned().unwrap_or(Value::Null));
    let no_autobump = get("no_autobump_args").filter(|args| args.is_object());
    object.insert("autobump".into(), no_autobump.is_none().into());
    object.insert(
        "no_autobump_message".into(),
        no_autobump.and_then(|args| args.get(":because")).and_then(Value::as_str).map(|text| unsymbol(text).to_owned()).into(),
    );
    object.insert("skip_livecheck".into(), false.into());
    let mut bottle = Map::new();
    if let (Some(checksum), Some(_)) = (get("bottle_checksum").and_then(Value::as_str), stable_args) {
        let platform_tag = config.platform.bottle_tag();
        let tag = get("bottle_tag").and_then(Value::as_str).map_or(platform_tag, |tag| unsymbol(tag).to_owned());
        let cellar = get("bottle_cellar").and_then(Value::as_str).unwrap_or(":any_skip_relocation");
        let cellar = crate::api::expand_placeholders(cellar.strip_prefix('\\').unwrap_or(cellar), paths);
        let mut files = Map::new();
        files.insert(
            tag,
            json!({ "cellar": cellar, "url": super::cache::bottle_url(name, checksum), "sha256": checksum }),
        );
        bottle.insert(
            "stable".into(),
            json!({
                "rebuild": get("bottle_rebuild").cloned().unwrap_or_else(|| 0.into()),
                "root_url": super::cache::bottle_domain(),
                "files": files,
            }),
        );
    }
    object.insert("bottle".into(), Value::Object(bottle));
    object.insert(
        "pour_bottle_only_if".into(),
        get("pour_bottle_args").and_then(|args| args.get(":only_if")).and_then(Value::as_str).map(|text| unsymbol(text).to_owned()).into(),
    );
    let keg_only_args = get("keg_only_args").and_then(Value::as_array).filter(|args| !args.is_empty());
    let keg_only = keg_only_args.is_some_and(|args| {
        config.platform.is_macos()
            || !matches!(args.first().and_then(Value::as_str), Some(":provided_by_macos" | ":shadowed_by_macos"))
    });
    object.insert("keg_only".into(), keg_only.into());
    object.insert(
        "keg_only_reason".into(),
        keg_only_args.map_or(Value::Null, |args| {
            let reason = args.first().and_then(Value::as_str).unwrap_or("");
            let reason = reason.strip_prefix('\\').unwrap_or(reason);
            json!({ "reason": reason, "explanation": args.get(1).and_then(Value::as_str).unwrap_or("") })
        }),
    );
    object.insert("options".into(), json!([]));
    let (stable_deps, stable_reqs) = declared(get("stable_dependencies"), get("stable_uses_from_macos"));
    dependency_keys(&stable_deps, &mut object);
    let (head_deps, head_reqs) = if head_args.is_some() {
        declared(get("head_dependencies"), get("head_uses_from_macos"))
    } else {
        (Vec::new(), Vec::new())
    };
    let mut requirements: Vec<(Requirement, Vec<&str>)> = Vec::new();
    for (list, spec_name) in [(stable_reqs, "stable"), (head_reqs, "head")] {
        for requirement in list {
            match requirements.iter_mut().find(|(known, _)| *known == requirement) {
                Some((_, specs)) => specs.push(spec_name),
                None => requirements.push((requirement, vec![spec_name])),
            }
        }
    }
    let requirements: Vec<Value> = requirements
        .into_iter()
        .map(|(requirement, specs)| {
            json!({
                "name": requirement.name,
                "cask": null,
                "download": null,
                "version": requirement.version,
                "contexts": requirement.contexts,
                "specs": specs,
            })
        })
        .collect();
    object.insert("requirements".into(), requirements.into());
    let conflicts = get("conflicts").and_then(Value::as_array).cloned().unwrap_or_default();
    object.insert(
        "conflicts_with".into(),
        conflicts.iter().filter_map(|conflict| conflict.get(0).cloned()).collect::<Vec<_>>().into(),
    );
    object.insert(
        "conflicts_with_reasons".into(),
        conflicts
            .iter()
            .map(|conflict| conflict.get(1).and_then(|options| options.get(":because")).cloned().unwrap_or(Value::Null))
            .collect::<Vec<_>>()
            .into(),
    );
    object.insert("link_overwrite".into(), get("link_overwrite_paths").cloned().unwrap_or_else(|| json!([])));
    let caveats = get("caveats").and_then(Value::as_str).map(|text| {
        let prefix = paths.prefix.to_string_lossy();
        let cellar = paths.cellar.to_string_lossy();
        crate::api::expand_placeholders(text, paths)
            .replace(prefix.as_ref(), "$HOMEBREW_PREFIX")
            .replace(cellar.as_ref(), "$HOMEBREW_CELLAR")
    });
    object.insert("caveats".into(), caveats.into());
    let rack = Rack::read(paths, name);
    let installed = rack.as_ref().map(installed_kegs).unwrap_or_default();
    object.insert("installed".into(), installed.into());
    object.insert("linked_keg".into(), rack.as_ref().and_then(|rack| rack.linked.clone()).into());
    object.insert("pinned".into(), rack.as_ref().is_some_and(|rack| rack.pinned.is_some()).into());
    object.insert(
        "outdated".into(),
        rack.as_ref().is_some_and(|rack| !crate::outdated::outdated_kegs(index, rack, id).is_empty()).into(),
    );
    Lifecycle::from_record(&record).insert(&mut object);
    object.insert("post_install_steps".into(), get("post_install_steps").cloned().unwrap_or_else(|| json!([])));
    object.insert("post_install_defined".into(), false.into());
    object.insert("service".into(), service(&record, paths));
    object.insert("tap_git_head".into(), index.meta.formula_tap_git_head.clone().into());
    object.insert("ruby_source_path".into(), ruby_source_path(name).into());
    object.insert(
        "ruby_source_checksum".into(),
        get("ruby_source_checksum").map_or_else(|| json!({}), |sum| json!({ "sha256": sum })),
    );
    if head_args.is_some() && head_deps != stable_deps {
        let mut head = Map::new();
        dependency_keys(&head_deps, &mut head);
        object.insert("head_dependencies".into(), Value::Object(head));
    }
    Ok(Value::Object(object))
}

/// A minimal object for an installed tap formula that the index does not
/// know (ferment cannot read tap formula files yet): name, tap and the
/// installed kegs.
pub fn installed_tap_formula(rack: &Rack) -> Value {
    json!({
        "name": rack.name,
        "full_name": rack.full_name(),
        "tap": rack.tap(),
        "installed": installed_kegs(rack),
        "linked_keg": rack.linked,
        "pinned": rack.pinned.is_some(),
        "outdated": false,
    })
}

/// brew's `Cask#to_h` (filled in below).
pub fn cask(config: &Config, index: &Index, id: crate::index::CaskId) -> anyhow::Result<Value> {
    let _ = (config, index, id);
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn licenses_render_like_spdx() {
        let all = json!({":all_of": ["BSD-3-Clause", {"GPL-2.0-or-later": {":with": "x-exception"}}]});
        assert_eq!(license_string(&all, false), "BSD-3-Clause AND (GPL-2.0-or-later WITH x-exception)");
        let with = json!({"GPL-3.0-or-later": {":with": "GCC-exception-3.1"}});
        assert_eq!(license_string(&with, false), "GPL-3.0-or-later WITH GCC-exception-3.1");
        assert_eq!(license_string(&json!(":public_domain"), false), "LicenseRef-Homebrew-public-domain");
    }

    #[test]
    fn symbols_lose_their_colon() {
        assert_eq!(decode(&json!({":because": ":unmaintained"})), json!({"because": "unmaintained"}));
        assert_eq!(unsymbol("\\:literal"), ":literal");
    }
}
