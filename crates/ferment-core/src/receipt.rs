//! Write `INSTALL_RECEIPT.json` exactly as brew does for a poured bottle.

use crate::api::FormulaRecord;
use crate::config::Config;
use crate::index::{FormulaId, Index};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::path::Path;

/// A runtime dependency as recorded in the receipt.
pub struct DepEntry {
    pub id: FormulaId,
    pub declared_directly: bool,
}

/// Everything needed to write one receipt.
pub struct ReceiptInput<'a> {
    pub record: &'a FormulaRecord,
    pub tab: Option<&'a Value>,
    pub on_request: bool,
    pub changed_files: Vec<String>,
    pub runtime_dependencies: &'a [DepEntry],
}

/// Build the receipt JSON with brew's key order (`Tab#to_json`).
pub fn build(config: &Config, index: &Index, input: &ReceiptInput<'_>) -> Value {
    let tab = input.tab;
    let from_tab = |key: &str| tab.and_then(|tab| tab.get(key)).cloned();
    let record = input.record;
    let mut out = Map::new();
    out.insert(
        "homebrew_version".into(),
        from_tab("homebrew_version")
            .unwrap_or_else(|| Value::String(index.meta.homebrew_version.clone())),
    );
    out.insert("used_options".into(), json!([]));
    out.insert("unused_options".into(), json!([]));
    out.insert("built_as_bottle".into(), Value::Bool(true));
    if let Some(cellar) = record
        .bottle_cellar
        .as_deref()
        .filter(|cellar| cellar.starts_with('/'))
        && let Some(prefix) = Path::new(cellar).parent()
    {
        out.insert(
            "built_prefix".into(),
            Value::String(prefix.to_string_lossy().into_owned()),
        );
    }
    if let Some(padded) = from_tab("padded_prefix") {
        out.insert("padded_prefix".into(), padded);
    }
    out.insert("poured_from_bottle".into(), Value::Bool(true));
    out.insert("loaded_from_api".into(), Value::Bool(true));
    out.insert("loaded_from_internal_api".into(), Value::Bool(true));
    out.insert("installed_on_request".into(), Value::Bool(input.on_request));
    out.insert("changed_files".into(), json!(input.changed_files));
    for key in ["linkage_files", "binary_relocation_files"] {
        if let Some(value) = from_tab(key) {
            out.insert(key.into(), value);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    out.insert("time".into(), json!(now));
    out.insert(
        "source_modified_time".into(),
        from_tab("source_modified_time").unwrap_or(json!(0)),
    );
    if let Some(stdlib) = from_tab("stdlib").filter(|value| !value.is_null()) {
        out.insert("stdlib".into(), stdlib);
    }
    out.insert(
        "compiler".into(),
        from_tab("compiler").unwrap_or_else(|| json!("clang")),
    );
    out.insert("aliases".into(), json!(record.aliases));
    let deps: Vec<Value> = input
        .runtime_dependencies
        .iter()
        .map(|dep| {
            let mut entry = Map::new();
            entry.insert("full_name".into(), json!(index.formula_name(dep.id)));
            entry.insert("version".into(), json!(index.formula_version(dep.id)));
            entry.insert("revision".into(), json!(index.formula_revision(dep.id)));
            entry.insert(
                "bottle_rebuild".into(),
                json!(index.formula_rebuild(dep.id)),
            );
            entry.insert(
                "pkg_version".into(),
                json!(index.formula_pkg_version(dep.id)),
            );
            entry.insert("declared_directly".into(), json!(dep.declared_directly));
            if let Ok(dep_record) = index.formula_record(dep.id)
                && let Some(compatibility) = dep_record.compatibility_version
            {
                entry.insert("compatibility_version".into(), json!(compatibility));
            }
            Value::Object(entry)
        })
        .collect();
    out.insert("runtime_dependencies".into(), Value::Array(deps));
    let tag = config.platform.bottle_tag();
    let source_path = crate::index::jws_path(&config.paths.api_cache(), &tag);
    out.insert(
        "source".into(),
        json!({
            "spec": "stable",
            "versions": {
                "stable": record.version(),
                "head": null,
                "version_scheme": record.version_scheme,
                "compatibility_version": null,
            },
            "path": source_path.to_string_lossy(),
            "tap_git_head": null,
            "tap": "homebrew/core",
        }),
    );
    out.insert("arch".into(), json!(config.platform.arch_name()));
    out.insert(
        "built_on".into(),
        from_tab("built_on").unwrap_or(Value::Null),
    );
    Value::Object(out)
}

/// Write the receipt into the keg (pretty JSON, no trailing newline).
pub fn write(keg: &Path, receipt: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(receipt)?;
    crate::store::write_atomic(&keg.join("INSTALL_RECEIPT.json"), text.as_bytes())
}
