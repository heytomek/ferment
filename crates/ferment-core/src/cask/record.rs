//! Turn an internal-API cask record into typed artifacts.
//!
//! The API encodes Ruby symbols as strings with a leading `:` and escapes a
//! real string that starts with `:` or `\` with one `\`. Artifacts arrive as
//! `[":stanza", args?, kwargs?, ":empty_block"?]` tuples; the receipt stores
//! them as `{"stanza": [args..., kwargs?]}` with plain strings. Both forms are
//! normalised into [`Artifact`] (key, args, kwargs) with symbols decoded and
//! path placeholders replaced, so install and uninstall share one parser.

use crate::api::CaskRecord;
use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};
use std::path::PathBuf;

/// Values for the API's path placeholders. `appdir` is the effective appdir,
/// so `--appdir` also moves `$APPDIR/...` paths.
#[derive(Debug, Clone)]
pub struct Placeholders {
    pub appdir: String,
    pub prefix: String,
    pub cellar: String,
    pub home: String,
}

impl Placeholders {
    /// Decode one API string: drop the `\` escape and replace placeholders.
    pub fn expand(&self, text: &str) -> String {
        let text = text.strip_prefix('\\').unwrap_or(text);
        if !text.contains('$') {
            return text.to_owned();
        }
        text.replace("/$HOME", &self.home)
            .replace("$HOMEBREW_PREFIX", &self.prefix)
            .replace("$HOMEBREW_CELLAR", &self.cellar)
            .replace("$APPDIR", &self.appdir)
    }
}

/// Decode symbols (`":x"` → `"x"`), escapes and placeholders in a whole tree.
pub fn decode(value: &Value, placeholders: &Placeholders) -> Value {
    match value {
        Value::String(text) => Value::String(match text.strip_prefix(':') {
            Some(symbol) => symbol.to_owned(),
            None => placeholders.expand(text),
        }),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| decode(item, placeholders))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    (
                        key.strip_prefix(':').unwrap_or(key).to_owned(),
                        decode(value, placeholders),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Install order (brew `AbstractArtifact` ranks; lower runs first).
pub fn rank(key: &str) -> u8 {
    match key {
        "preflight_steps" => 0,
        "uninstall_preflight_steps" => 1,
        "preflight" => 2,
        "uninstall" => 3,
        "generated_script" => 4,
        "installer" => 5,
        "pkg" => 6,
        "binary" | "command_wrapper" => 8,
        "manpage" => 9,
        "bash_completion" | "zsh_completion" | "fish_completion" | "pwsh_completion" => 10,
        "generate_completions_from_executable" => 11,
        "postflight_steps" => 12,
        "uninstall_postflight_steps" => 13,
        "postflight" | "uninstall_preflight" | "uninstall_postflight" => 14,
        "zap" => 15,
        _ => 7,
    }
}

/// Artifacts that are moved into a target directory. The tuple is the
/// config key of the default directory (`None`: `target:` is required) and
/// brew's English name used in messages.
pub fn moved_kind(key: &str) -> Option<(Option<&'static str>, &'static str)> {
    Some(match key {
        "app" => (Some("appdir"), "App"),
        "suite" => (Some("appdir"), "App Suite"),
        "artifact" => (None, "Generic Artifact"),
        "app_image" => (Some("appimagedir"), "App Image"),
        "colorpicker" => (Some("colorpickerdir"), "Colorpicker"),
        "prefpane" => (Some("prefpanedir"), "Preference Pane"),
        "qlplugin" => (Some("qlplugindir"), "Quicklook Plugin"),
        "mdimporter" => (Some("mdimporterdir"), "Spotlight metadata importer"),
        "dictionary" => (Some("dictionarydir"), "Dictionary"),
        "font" => (Some("fontdir"), "Font"),
        "service" => (Some("servicedir"), "Service"),
        "input_method" => (Some("input_methoddir"), "Input Method"),
        "internet_plugin" => (Some("internet_plugindir"), "Internet Plugin"),
        "keyboard_layout" => (Some("keyboard_layoutdir"), "Keyboard Layout"),
        "audio_unit_plugin" => (Some("audio_unit_plugindir"), "Audio Unit Plugin"),
        "vst_plugin" => (Some("vst_plugindir"), "VST Plugin"),
        "vst3_plugin" => (Some("vst3_plugindir"), "VST3 Plugin"),
        "screen_saver" => (Some("screen_saverdir"), "Screen Saver"),
        _ => return None,
    })
}

/// Every stanza key brew's loader accepts as an artifact.
const KNOWN: &[&str] = &[
    "app",
    "suite",
    "artifact",
    "app_image",
    "colorpicker",
    "prefpane",
    "qlplugin",
    "mdimporter",
    "dictionary",
    "font",
    "service",
    "input_method",
    "internet_plugin",
    "keyboard_layout",
    "audio_unit_plugin",
    "vst_plugin",
    "vst3_plugin",
    "screen_saver",
    "binary",
    "command_wrapper",
    "manpage",
    "bash_completion",
    "zsh_completion",
    "fish_completion",
    "pwsh_completion",
    "generate_completions_from_executable",
    "pkg",
    "installer",
    "generated_script",
    "stage_only",
    "uninstall",
    "zap",
    "preflight_steps",
    "postflight_steps",
    "uninstall_preflight_steps",
    "uninstall_postflight_steps",
    "preflight",
    "postflight",
    "uninstall_preflight",
    "uninstall_postflight",
];

/// One artifact stanza, decoded. `args` are the positional arguments and
/// `kwargs` the keyword arguments, both with plain (not `:`-prefixed) keys.
#[derive(Debug, Clone, PartialEq)]
pub struct Artifact {
    pub key: String,
    pub args: Vec<Value>,
    pub kwargs: Map<String, Value>,
}

impl Artifact {
    /// Decode one `raw_artifacts` tuple. Unknown stanzas return `None`.
    pub fn from_api(tuple: &Value, placeholders: &Placeholders) -> Option<Artifact> {
        let items = tuple.as_array()?;
        let key = items.first()?.as_str()?.strip_prefix(':')?.to_owned();
        if !KNOWN.contains(&key.as_str()) {
            return None;
        }
        let mut args = Vec::new();
        let mut kwargs = Map::new();
        for item in &items[1..] {
            match decode(item, placeholders) {
                Value::Array(list) => args = list,
                Value::Object(map) => kwargs = map,
                // `:empty_block`: a Ruby block the API cannot carry.
                _ => {}
            }
        }
        Some(Artifact { key, args, kwargs })
    }

    /// Decode one receipt `uninstall_artifacts` entry (`{"binary": ["op"]}`).
    pub fn from_receipt(entry: &Value) -> Option<Artifact> {
        let (key, value) = entry.as_object()?.iter().next()?;
        let mut args = match value {
            Value::Array(list) => list.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        let kwargs = match args.last() {
            Some(Value::Object(map)) => {
                let map = map.clone();
                args.pop();
                map
            }
            _ => Map::new(),
        };
        Some(Artifact {
            key: key.clone(),
            args,
            kwargs,
        })
    }

    /// The receipt form: `{"key": [args..., kwargs]}`. Generated completions
    /// always carry their three keywords, as brew writes them.
    pub fn to_receipt(&self) -> Value {
        let mut list = self.args.clone();
        let mut kwargs = self.kwargs.clone();
        if self.key == "generate_completions_from_executable" {
            let mut ordered = Map::new();
            for name in ["base_name", "shell_parameter_format", "shells"] {
                ordered.insert(name.to_owned(), kwargs.remove(name).unwrap_or(Value::Null));
            }
            ordered.extend(kwargs);
            kwargs = ordered;
        }
        if !kwargs.is_empty() {
            list.push(Value::Object(kwargs));
        }
        let mut out = Map::new();
        out.insert(self.key.clone(), Value::Array(list));
        Value::Object(out)
    }

    pub fn rank(&self) -> u8 {
        rank(&self.key)
    }

    /// The first positional argument as a string.
    pub fn source(&self) -> Result<&str> {
        self.args.first().and_then(Value::as_str).with_context(|| {
            format!("the `{}` stanza has no source path. The cask record is malformed; run `fm update` and try again", self.key)
        })
    }

    pub fn target(&self) -> Option<&str> {
        self.kwargs.get("target").and_then(Value::as_str)
    }

    /// Whether this artifact has an uninstall phase (and so belongs in the
    /// receipt's `uninstall_artifacts`).
    pub fn has_uninstall_phase(&self) -> bool {
        !matches!(
            self.key.as_str(),
            "pkg" | "installer" | "generated_script" | "stage_only"
        )
    }

    /// Whether installing this artifact needs `sudo`.
    pub fn requires_sudo(&self) -> bool {
        match self.key.as_str() {
            "pkg" | "keyboard_layout" => true,
            "installer" => {
                self.kwargs
                    .get("script")
                    .and_then(|script| script.get("sudo"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            key if key.ends_with("_steps") => self.steps().iter().any(|step| {
                step.get("type").and_then(Value::as_str) == Some("delete_keychain_certificate")
                    || step.get("sudo").and_then(Value::as_bool) == Some(true)
            }),
            _ => false,
        }
    }

    /// The steps of a `*_steps` stanza.
    pub fn steps(&self) -> &[Value] {
        self.kwargs
            .get("steps")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Decode and stable-sort the artifacts of a record by rank.
pub fn artifacts(record: &CaskRecord, placeholders: &Placeholders) -> Vec<Artifact> {
    let mut list: Vec<Artifact> = record
        .raw_artifacts
        .iter()
        .filter_map(|tuple| Artifact::from_api(tuple, placeholders))
        .collect();
    list.sort_by_key(Artifact::rank);
    list
}

/// A locale such as `en`, `zh-Hant` or `pt-BR`.
#[derive(Debug, PartialEq, Eq)]
struct Locale<'a> {
    language: Option<&'a str>,
    script: Option<&'a str>,
    region: Option<&'a str>,
}

fn parse_locale(text: &str) -> Option<Locale<'_>> {
    let mut locale = Locale {
        language: None,
        script: None,
        region: None,
    };
    for (index, part) in text.split(['-', '_']).enumerate() {
        let letters = part.chars().all(|ch| ch.is_ascii_alphabetic());
        match part.len() {
            2 | 3 if index == 0 && letters => locale.language = Some(part),
            4 if letters && locale.script.is_none() => locale.script = Some(part),
            2 | 3 if index > 0 && (letters || part.chars().all(|ch| ch.is_ascii_digit())) => {
                locale.region = Some(part)
            }
            _ => return None,
        }
    }
    Some(locale)
}

/// brew's `Locale#include?`: every field the candidate names must match.
fn locale_includes(locale: &Locale<'_>, candidate: &Locale<'_>) -> bool {
    let same = |a: Option<&str>, b: Option<&str>| {
        b.is_none() || a.zip(b).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
    };
    same(locale.language, candidate.language)
        && same(locale.script, candidate.script)
        && same(locale.region, candidate.region)
}

/// Pick the language variation for `languages` (in preference order), else
/// the default one. Returns the index into `record.language_variations`.
pub fn select_language(record: &CaskRecord, languages: &[String]) -> Option<usize> {
    let groups: Vec<Vec<&str>> = record
        .language_variations
        .iter()
        .map(|variation| {
            variation
                .get(":languages")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default()
        })
        .collect();
    for language in languages {
        let Some(wanted) = parse_locale(language) else {
            continue;
        };
        let exact = groups.iter().position(|group| {
            group
                .iter()
                .any(|item| parse_locale(item).is_some_and(|l| l == wanted))
        });
        let found = exact.or_else(|| {
            groups.iter().position(|group| {
                group
                    .iter()
                    .any(|item| parse_locale(item).is_some_and(|l| locale_includes(&wanted, &l)))
            })
        });
        if found.is_some() {
            return found;
        }
    }
    record
        .language_variations
        .iter()
        .position(|variation| variation.get(":default").and_then(Value::as_bool) == Some(true))
}

/// Parse a cask record from its API JSON, applying the chosen language
/// variation's overrides. Returns the record and the language value.
pub fn load(
    json: &[u8],
    token: &str,
    languages: impl FnOnce() -> Vec<String>,
) -> Result<(CaskRecord, Option<String>)> {
    let mut map: Map<String, Value> = serde_json::from_slice(json)
        .with_context(|| format!("parse the API record of cask {token}"))?;
    let has_variations = map
        .get("language_variations")
        .and_then(Value::as_array)
        .is_some_and(|list| !list.is_empty());
    let mut language = None;
    if has_variations {
        let probe: CaskRecord = serde_json::from_value(Value::Object(map.clone()))
            .with_context(|| format!("parse the API record of cask {token}"))?;
        if let Some(index) = select_language(&probe, &languages()) {
            let variation = &probe.language_variations[index];
            language = variation
                .get(":value")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(overrides) = variation.get(":overrides").and_then(Value::as_object) {
                for (key, value) in overrides {
                    map.insert(key.clone(), value.clone());
                }
            }
        }
    }
    let record = serde_json::from_value(Value::Object(map))
        .with_context(|| format!("parse the API record of cask {token}"))?;
    Ok((record, language))
}

/// The user's preferred languages from `defaults read -g AppleLanguages`.
/// Only casks with language variations need this, so it runs on demand.
pub fn system_languages() -> Vec<String> {
    let Ok(output) = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            line.trim()
                .trim_end_matches(',')
                .trim_matches('"')
                .to_owned()
        })
        .filter(|line| !line.is_empty() && line != "(" && line != ")")
        .collect()
}

/// `depends_on` macOS rules. Returns an error text when the running macOS
/// does not satisfy them.
pub fn check_macos(
    token: &str,
    depends_on: Option<&Value>,
    macos_major: Option<u32>,
) -> Result<()> {
    let Some(depends_on) = depends_on else {
        return Ok(());
    };
    let codename_version = |symbol: &str| -> Option<u32> {
        let name = symbol.trim_start_matches(':');
        crate::config::MACOS_CODENAMES
            .iter()
            .find(|(_, codename)| *codename == name)
            .map(|(version, _)| *version)
    };
    let pretty = |symbol: &str| -> String {
        symbol
            .trim_start_matches(':')
            .split('_')
            .map(|word| {
                let mut chars = word.chars();
                chars
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    if depends_on.get(":linux").is_some() && depends_on.get(":macos").is_none() {
        bail!("{token}: This cask requires Linux.");
    }
    let Some(current) = macos_major else {
        // brew's Linux `check_stanza_os_requirements`.
        if depends_on.get(":macos").is_some() || depends_on.get(":maximum_macos").is_some() {
            bail!("{token}: This cask requires macOS.");
        }
        return Ok(());
    };
    match depends_on.get(":macos") {
        Some(Value::String(symbol)) if symbol != ":any" => {
            if let Some(minimum) = codename_version(symbol)
                && current < minimum
            {
                bail!(
                    "{token}: This cask does not run on macOS versions older than {}.",
                    pretty(symbol)
                );
            }
        }
        Some(Value::Array(list)) => {
            let symbols: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
            if !symbols
                .iter()
                .any(|symbol| codename_version(symbol) == Some(current))
            {
                let names: Vec<String> = symbols.iter().map(|symbol| pretty(symbol)).collect();
                bail!(
                    "{token}: This cask does not run on macOS versions other than {}.",
                    sentence(&names)
                );
            }
        }
        _ => {}
    }
    if let Some(Value::String(symbol)) = depends_on.get(":maximum_macos")
        && let Some(maximum) = codename_version(symbol)
        && current > maximum
    {
        bail!(
            "{token}: This cask does not run on macOS versions newer than {}.",
            pretty(symbol)
        );
    }
    Ok(())
}

/// `depends_on arch:` check.
pub fn check_arch(
    token: &str,
    depends_on: Option<&Value>,
    arch: crate::config::Arch,
) -> Result<()> {
    let Some(wanted) = depends_on.and_then(|value| value.get(":arch")) else {
        return Ok(());
    };
    let wanted: Vec<&str> = match wanted {
        Value::String(one) => vec![one.as_str()],
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => return Ok(()),
    };
    let current = match arch {
        crate::config::Arch::Arm64 => ":arm",
        crate::config::Arch::X86_64 => ":intel",
    };
    let normalised: Vec<&str> = wanted
        .iter()
        .map(|item| {
            if *item == ":arm64" {
                ":arm"
            } else if *item == ":x86_64" {
                ":intel"
            } else {
                item
            }
        })
        .collect();
    if !normalised.contains(&current) {
        let list: Vec<String> = normalised
            .iter()
            .map(|item| format!("{{type: {item}, bits: 64}}"))
            .collect();
        bail!(
            "{token}: This cask depends on hardware architecture being one of [{}], but you are running {{type: {current}, bits: 64}}.",
            list.join(", ")
        );
    }
    Ok(())
}

/// brew's `to_sentence`.
pub fn sentence(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Expand a leading `~` with `home`.
pub fn expand_tilde(text: &str, home: &std::path::Path) -> PathBuf {
    match text.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn placeholders() -> Placeholders {
        Placeholders {
            appdir: "/A".into(),
            prefix: "/P".into(),
            cellar: "/P/Cellar".into(),
            home: "/H".into(),
        }
    }

    #[test]
    fn every_tuple_shape_decodes() {
        let p = placeholders();
        let cases = [
            (json!([":zap"]), "zap", json!([]), json!({})),
            (
                json!([":app", ["Firefox.app"]]),
                "app",
                json!(["Firefox.app"]),
                json!({}),
            ),
            (
                json!([":uninstall", {":quit": "org.mozilla.firefox"}]),
                "uninstall",
                json!([]),
                json!({"quit": "org.mozilla.firefox"}),
            ),
            (
                json!([":postflight", ":empty_block"]),
                "postflight",
                json!([]),
                json!({}),
            ),
            (
                json!([":binary", ["op"], {":target": "/$HOME/bin/op"}]),
                "binary",
                json!(["op"]),
                json!({"target": "/H/bin/op"}),
            ),
            (
                json!([":binary", ["$APPDIR/X.app/x"], ":empty_block"]),
                "binary",
                json!(["/A/X.app/x"]),
                json!({}),
            ),
            (
                json!([":uninstall", {":delete": "$HOMEBREW_PREFIX/x"}, ":empty_block"]),
                "uninstall",
                json!([]),
                json!({"delete": "/P/x"}),
            ),
            (
                json!([":generate_completions_from_executable", ["op", "completion"], {":shells": [":bash"]}, ":empty_block"]),
                "generate_completions_from_executable",
                json!(["op", "completion"]),
                json!({"shells": ["bash"]}),
            ),
        ];
        for (tuple, key, args, kwargs) in cases {
            let artifact = Artifact::from_api(&tuple, &p).unwrap();
            assert_eq!(artifact.key, key);
            assert_eq!(Value::Array(artifact.args.clone()), args);
            assert_eq!(Value::Object(artifact.kwargs.clone()), kwargs);
            // The receipt form round-trips.
            assert_eq!(
                Artifact::from_receipt(&artifact.to_receipt()).unwrap().key,
                key
            );
        }
        // An escaped string that starts with `:` keeps its colon.
        let artifact =
            Artifact::from_api(&json!([":artifact", ["\\:odd"], {":target": "~/x"}]), &p).unwrap();
        assert_eq!(artifact.args, [json!(":odd")]);
        assert!(Artifact::from_api(&json!([":unknown_stanza", ["x"]]), &p).is_none());
    }

    #[test]
    fn receipt_form_matches_brew() {
        let p = placeholders();
        let artifact =
            Artifact::from_api(&json!([":generate_completions_from_executable", ["op", "completion"], {":shells": [":bash", ":zsh", ":fish"]}]), &p)
                .unwrap();
        assert_eq!(
            artifact.to_receipt(),
            json!({"generate_completions_from_executable": ["op", "completion", {"base_name": null, "shell_parameter_format": null, "shells": ["bash", "zsh", "fish"]}]})
        );
        let zap = Artifact::from_api(&json!([":zap", {":trash": "~/.config/op"}]), &p).unwrap();
        assert_eq!(
            zap.to_receipt(),
            json!({"zap": [{"trash": "~/.config/op"}]})
        );
        let back = Artifact::from_receipt(&json!({"binary": ["op", {"target": "x"}]})).unwrap();
        assert_eq!(back.target(), Some("x"));
    }

    #[test]
    fn rank_order_is_stable() {
        let record = CaskRecord {
            raw_artifacts: vec![
                json!([":zap", {":trash": "~/x"}]),
                json!([":binary", ["b1"]]),
                json!([":app", ["A.app"]]),
                json!([":uninstall", {":quit": "x"}]),
                json!([":binary", ["b2"]]),
                json!([":postflight_steps", {":steps": []}]),
                json!([":preflight_steps", {":steps": []}]),
                json!([":pkg", ["x.pkg"]]),
                json!([":font", ["f.ttf"]]),
                json!([":manpage", ["x.1"]]),
            ],
            ..CaskRecord::default()
        };
        let order: Vec<String> = artifacts(&record, &placeholders())
            .into_iter()
            .map(|a| {
                format!(
                    "{}{}",
                    a.key,
                    a.args.first().and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        assert_eq!(
            order,
            [
                "preflight_steps",
                "uninstall",
                "pkgx.pkg",
                "appA.app",
                "fontf.ttf",
                "binaryb1",
                "binaryb2",
                "manpagex.1",
                "postflight_steps",
                "zap"
            ]
        );
    }

    #[test]
    fn placeholders_follow_the_effective_appdir() {
        let p = placeholders();
        assert_eq!(p.expand("$APPDIR/Docker.app"), "/A/Docker.app");
        assert_eq!(p.expand("/$HOME/Library/x"), "/H/Library/x");
        assert_eq!(
            p.expand("$HOMEBREW_PREFIX/Caskroom/x/1.0/y"),
            "/P/Caskroom/x/1.0/y"
        );
        assert_eq!(p.expand("~/kept"), "~/kept");
    }

    #[test]
    fn language_selection_prefers_exact_then_included_then_default() {
        let record = CaskRecord {
            language_variations: vec![
                json!({":languages": ["en-GB"], ":value": "en-GB", ":overrides": {"sha256": "gb"}}),
                json!({":languages": ["en"], ":default": true, ":value": "en-US"}),
                json!({":languages": ["de"], ":value": "de", ":overrides": {"sha256": "de"}}),
            ],
            ..CaskRecord::default()
        };
        assert_eq!(select_language(&record, &["en-GB".into()]), Some(0));
        assert_eq!(select_language(&record, &["en-CA".into()]), Some(1));
        assert_eq!(
            select_language(&record, &["fr".into(), "de-AT".into()]),
            Some(2)
        );
        assert_eq!(select_language(&record, &["fr".into()]), Some(1));
        let json = serde_json::to_vec(&json!({
            "version": "1", "sha256": "default", "url_args": ["u"],
            "language_variations": record.language_variations,
        }))
        .unwrap();
        let (loaded, language) = load(&json, "x", || vec!["de".into()]).unwrap();
        assert_eq!(loaded.sha256.as_deref(), Some("de"));
        assert_eq!(language.as_deref(), Some("de"));
    }

    #[test]
    fn macos_and_arch_requirements() {
        assert!(
            check_macos("x", Some(&json!({":macos": ":sonoma"})), Some(13))
                .unwrap_err()
                .to_string()
                .contains("older than Sonoma")
        );
        assert!(check_macos("x", Some(&json!({":macos": ":sonoma"})), Some(27)).is_ok());
        // Linux (no macOS version): brew refuses any macOS dependency.
        assert!(
            check_macos("x", Some(&json!({":macos": ":sonoma"})), None)
                .unwrap_err()
                .to_string()
                .contains("This cask requires macOS.")
        );
        assert!(
            check_macos("x", Some(&json!({":maximum_macos": ":ventura"})), Some(14))
                .unwrap_err()
                .to_string()
                .contains("newer than Ventura")
        );
        let error = check_macos(
            "x",
            Some(&json!({":macos": [":big_sur", ":monterey"]})),
            Some(27),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("other than Big Sur and Monterey")
        );
        assert!(
            check_arch(
                "x",
                Some(&json!({":arch": ":intel"})),
                crate::config::Arch::Arm64
            )
            .is_err()
        );
        assert!(
            check_arch(
                "x",
                Some(&json!({":arch": ":arm64"})),
                crate::config::Arch::Arm64
            )
            .is_ok()
        );
    }
}
