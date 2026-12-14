//! Homebrew's declarative install steps (`post_install_steps` in formulae,
//! `preflight_steps`, `postflight_steps`, `uninstall_preflight_steps` and
//! `uninstall_postflight_steps` in casks).
//!
//! A port of `Homebrew::InstallSteps::DSL` (`Library/Homebrew/install_steps.rb`):
//! each DSL call becomes one step object (`{"type": ..., fields}`) with path
//! specs `{"base", "formula", "path"}`, guards from `if_path_exists`,
//! `unless_path_exists`, `on_macos` and `on_linux`, and brew's compaction
//! (blank values dropped, `after args before content env overwrite` kept and
//! moved last). ferment-core runs the steps; this module only records them.

use serde_json::{Map, Value as Json};

use crate::interp::{Args, BlockArg, Collector, Flow, Interp, R, invalid, unsupported};
use crate::value::Value;

/// Values brew keeps even when blank, appended after the other fields.
const PRESERVED: [&str; 6] = ["after", "args", "before", "content", "env", "overwrite"];

/// Template tokens that start an absolute path, so no default base applies.
const ABSOLUTE_TOKENS: &[&str] = &[
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "prefix",
    "opt_prefix",
    "bin",
    "sbin",
    "lib",
    "libexec",
    "share",
    "pkgshare",
    "var",
    "etc",
    "pkgetc",
    "staged_path",
    "appdir",
    "caskroom_path",
    "temp",
    "rack",
    "bash_completion",
    "zsh_completion",
    "fish_completion",
    "pwsh_completion",
];

/// The `version` object inside a steps block: it renders as `{{version}}`.
pub(crate) const TEMPLATE_VERSION: &str = "{{version}}";

/// Steps collected while a steps block runs.
#[derive(Default)]
pub(crate) struct StepsState {
    pub steps: Vec<Json>,
    guards: Vec<Json>,
    next_guard_id: usize,
    default_base: Option<&'static str>,
    default_source_base: Option<&'static str>,
    default_target_base: Option<&'static str>,
}

/// `(default_base, default_source_base, default_target_base)`.
pub(crate) type Defaults = (
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
);

/// Formula `post_install_steps` bases.
pub(crate) const FORMULA_DEFAULTS: Defaults = (None, Some("prefix"), Some("prefix"));
/// Cask `*_steps` bases.
pub(crate) const CASK_DEFAULTS: Defaults = (
    Some("staged_path"),
    Some("staged_path"),
    Some("staged_path"),
);

/// Rails' `deep_compact_blank`: drops `nil`, `false`, blank strings and
/// empty collections (after compacting their contents). Numbers stay.
fn compact(value: Json) -> Option<Json> {
    match value {
        Json::Null | Json::Bool(false) => None,
        Json::String(s) if s.trim().is_empty() => None,
        Json::Array(items) => {
            let items: Vec<Json> = items.into_iter().filter_map(compact).collect();
            (!items.is_empty()).then_some(Json::Array(items))
        }
        Json::Object(map) => {
            let map: Map<String, Json> = map
                .into_iter()
                .filter_map(|(k, v)| compact(v).map(|v| (k, v)))
                .collect();
            (!map.is_empty()).then_some(Json::Object(map))
        }
        other => Some(other),
    }
}

/// Prefix every object key with `:`, as the cask API encodes them.
pub(crate) fn cask_keys(value: Json) -> Json {
    match value {
        Json::Array(items) => Json::Array(items.into_iter().map(cask_keys).collect()),
        Json::Object(map) => Json::Object(
            map.into_iter()
                .map(|(k, v)| (format!(":{k}"), cask_keys(v)))
                .collect(),
        ),
        other => other,
    }
}

impl<'a> Interp<'a> {
    /// Run a steps block and return its steps.
    pub(crate) fn collect_steps(
        &mut self,
        block: &BlockArg<'a>,
        defaults: Defaults,
        line: usize,
    ) -> Result<Vec<Json>, Flow<'a>> {
        let (default_base, default_source_base, default_target_base) = defaults;
        let saved = std::mem::replace(
            &mut self.collector,
            Collector::Steps(StepsState {
                default_base,
                default_source_base,
                default_target_base,
                ..StepsState::default()
            }),
        );
        let result = self.yield_block(block, Vec::new(), line);
        let Collector::Steps(state) = std::mem::replace(&mut self.collector, saved) else {
            unreachable!("steps collector")
        };
        result?;
        Ok(state.steps)
    }

    fn steps_state(&mut self) -> &mut StepsState {
        match &mut self.collector {
            Collector::Steps(state) => state,
            _ => unreachable!("steps collector"),
        }
    }

    /// `{"base", "formula", "path"}`, with the default base unless the path
    /// is absolute (`/`, `~` or an absolute template token).
    fn path_spec(
        &self,
        path: &Value<'a>,
        base: Option<Value<'a>>,
        formula: Option<Value<'a>>,
        default: Option<&'static str>,
    ) -> Json {
        let path = path.to_s();
        let absolute = path.starts_with(['/', '~'])
            || ABSOLUTE_TOKENS
                .iter()
                .any(|token| path.starts_with(&format!("{{{{{token}}}}}")));
        let base = base
            .filter(|b| !matches!(b, Value::Nil))
            .map(|b| b.to_s())
            .or_else(|| (!absolute).then(|| default.map(str::to_owned)).flatten());
        let mut spec = Map::new();
        if let Some(base) = base.filter(|b| !b.is_empty()) {
            spec.insert("base".into(), Json::String(base));
        }
        if let Some(formula) = formula.filter(|f| !matches!(f, Value::Nil)) {
            spec.insert("formula".into(), Json::String(formula.to_s()));
        }
        if !path.is_empty() {
            spec.insert("path".into(), Json::String(path));
        }
        Json::Object(spec)
    }

    fn path_specs(
        &self,
        paths: &Value<'a>,
        base: Option<Value<'a>>,
        default: Option<&'static str>,
    ) -> Json {
        let items = match paths {
            Value::Array(items) => items.borrow().clone(),
            other => vec![other.clone()],
        };
        Json::Array(
            items
                .iter()
                .map(|p| self.path_spec(p, base.clone(), None, default))
                .collect(),
        )
    }

    /// Append one step: fields, `guards`, `type`, then the preserved keys.
    fn add_step(&mut self, kind: &str, fields: Vec<(&str, Json)>) {
        let state = self.steps_state();
        let mut step = Map::new();
        let mut preserved = Map::new();
        for (key, value) in fields {
            if PRESERVED.contains(&key) {
                preserved.insert(key.to_owned(), value);
            } else {
                step.insert(key.to_owned(), value);
            }
        }
        if !state.guards.is_empty() {
            step.insert("guards".into(), Json::Array(state.guards.clone()));
        }
        step.insert("type".into(), Json::String(kind.to_owned()));
        let mut step = match compact(Json::Object(step)) {
            Some(Json::Object(map)) => map,
            _ => Map::new(),
        };
        for key in PRESERVED {
            match preserved.remove(key) {
                None | Some(Json::Null) => {}
                Some(Json::Array(a)) if key == "args" && a.is_empty() => {}
                Some(Json::Object(m)) if key == "env" && m.is_empty() => {}
                Some(value) => {
                    step.insert(key.to_owned(), value);
                }
            }
        }
        state.steps.push(Json::Object(step));
    }

    fn with_guard(&mut self, mut guard: Map<String, Json>, args: &Args<'a>, line: usize) -> R<'a> {
        let Some(block) = &args.block else {
            return Err(invalid(line, "a steps guard needs a `do ... end` block"));
        };
        let state = self.steps_state();
        state.next_guard_id += 1;
        guard.insert("id".into(), Json::String(state.next_guard_id.to_string()));
        let previous = state.guards.clone();
        state.guards.push(Json::Object(guard));
        let result = self.yield_block(block, Vec::new(), line);
        self.steps_state().guards = previous;
        result.map(|_| Value::Nil)
    }

    /// A call inside a steps block. Only the step DSL is available there,
    /// as in brew (its DSL object is a `BasicObject`).
    pub(crate) fn steps_fn(&mut self, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let arg = |i: usize| args.pos.get(i).cloned().unwrap_or(Value::Nil);
        let kw = |key: &str| args.kw(key).filter(|v| !matches!(v, Value::Nil));
        let flag = |key: &str, default: bool| kw(key).map_or(default, |v| v.truthy());
        let text = |v: Option<Value<'a>>| v.map_or(Json::Null, |v| Json::String(v.to_s()));
        let state = match &self.collector {
            Collector::Steps(state) => (
                state.default_base,
                state.default_source_base,
                state.default_target_base,
            ),
            _ => unreachable!("steps collector"),
        };
        let (default_base, default_source, default_target) = state;
        let source = |me: &Self, at: usize| {
            me.path_spec(
                &arg(at),
                kw("source_base"),
                kw("source_formula"),
                default_source,
            )
        };
        let target = |me: &Self, at: usize, fallback: Option<&'static str>| {
            let base = kw("target_base").or_else(|| fallback.map(Value::sym));
            me.path_spec(&arg(at), base, kw("target_formula"), default_target)
        };
        let path = |me: &Self| me.path_spec(&arg(0), kw("base"), None, default_base);
        let sudo = || {
            kw("sudo").map_or(Json::Bool(false), |v| match v {
                Value::Sym(s) => Json::String(s.to_string()),
                other => Json::Bool(other.truthy()),
            })
        };
        let rebuild = |me: &mut Self, kind: &str, at: &str| {
            let spec = me.path_spec(
                &Value::str(at),
                Some(Value::sym("homebrew_prefix")),
                None,
                None,
            );
            me.add_step(kind, vec![("path", spec)]);
            Ok(Value::Nil)
        };
        match name {
            "formula_name" | "token" | "arch" | "name" => Ok(Value::str(format!("{{{{{name}}}}}"))),
            "version" => Ok(Value::Module(TEMPLATE_VERSION)),
            "if_path_exists" | "unless_path_exists" => {
                let Json::Object(mut guard) = path(self) else {
                    unreachable!("path spec is an object")
                };
                let condition = if name == "if_path_exists" {
                    "if_exists"
                } else {
                    "unless_exists"
                };
                guard.insert("condition".into(), Json::String(condition.into()));
                self.with_guard(guard, &args, line)
            }
            "on_macos" | "on_linux" => {
                let mut guard = Map::new();
                guard.insert("condition".into(), Json::String("on".into()));
                guard.insert("value".into(), Json::String(name["on_".len()..].into()));
                self.with_guard(guard, &args, line)
            }
            "mkdir" | "mkdir_p" | "touch" => {
                let spec = path(self);
                self.add_step(name, vec![("path", spec)]);
                Ok(Value::Nil)
            }
            "move" | "mv" => {
                let force = flag("force", false);
                let overwrite = flag("overwrite", true);
                let (source, target) = (source(self, 0), target(self, 1, None));
                let fields = if name == "mv" {
                    vec![
                        ("source", source),
                        ("target", target),
                        ("force", Json::Bool(false)),
                        ("overwrite", Json::Bool(overwrite || force)),
                        ("source_glob", Json::Bool(flag("source_glob", false))),
                    ]
                } else {
                    vec![
                        ("source", source),
                        ("target", target),
                        ("force", Json::Bool(force)),
                        ("overwrite", Json::Bool(overwrite)),
                        ("source_glob", Json::Bool(flag("source_glob", false))),
                    ]
                };
                self.add_step("move", fields);
                Ok(Value::Nil)
            }
            "move_children" | "move_contents" => {
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, 1, None)),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "copy" => {
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, 1, None)),
                    ("recursive", Json::Bool(flag("recursive", false))),
                    (
                        "overwrite",
                        if flag("overwrite", true) {
                            Json::Null
                        } else {
                            Json::Bool(false)
                        },
                    ),
                    ("source_glob", Json::Bool(flag("source_glob", false))),
                ];
                self.add_step("copy", fields);
                Ok(Value::Nil)
            }
            "remove" => {
                let fields = vec![
                    ("paths", self.path_specs(&arg(0), kw("base"), default_base)),
                    ("recursive", Json::Bool(flag("recursive", false))),
                    ("sudo", sudo()),
                    (
                        "symlink_target_contains",
                        text(kw("symlink_target_contains")),
                    ),
                    ("content_contains", text(kw("content_contains"))),
                ];
                self.add_step("remove", fields);
                Ok(Value::Nil)
            }
            "inreplace" => {
                let before = arg(1);
                // brew records `Regexp#source` and `Regexp#options`.
                let (source, options) = match &before {
                    Value::Regex(src) => crate::regex_source_and_options(src),
                    other => (other.to_s(), -1),
                };
                if options >= 0 {
                    crate::ruby_regex(&source, options).map_err(|what| {
                        unsupported(line, &what, "Ruby regular expressions without lookaround, atomic groups or backreferences")
                    })?;
                }
                let fields = vec![
                    ("path", path(self)),
                    ("before", Json::String(source)),
                    ("after", Json::String(arg(2).to_s())),
                    ("regexp", Json::Bool(options >= 0)),
                    (
                        "regexp_options",
                        if options >= 0 {
                            Json::from(options)
                        } else {
                            Json::Null
                        },
                    ),
                    ("skip_audit", Json::Bool(!flag("audit_result", true))),
                    ("first_only", Json::Bool(!flag("global", true))),
                ];
                self.add_step("inreplace", fields);
                Ok(Value::Nil)
            }
            "symlink" | "ln_s" | "ln_sf" => {
                let (force, uninstall) = match name {
                    "ln_s" => (flag("force", false), flag("uninstall", false)),
                    "ln_sf" => (true, flag("uninstall", false)),
                    _ => (
                        flag("force", false) || flag("overwrite", false),
                        flag("uninstall", false) || flag("remove_on_uninstall", false),
                    ),
                };
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, 1, None)),
                    ("force", if force { Json::Bool(true) } else { Json::Null }),
                    (
                        "uninstall",
                        if uninstall {
                            Json::Bool(true)
                        } else {
                            Json::Null
                        },
                    ),
                    ("source_glob", Json::Bool(flag("source_glob", false))),
                    ("sudo", sudo()),
                ];
                self.add_step("symlink", fields);
                Ok(Value::Nil)
            }
            "link_dir" | "symlink_tree" => {
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, 1, Some("homebrew_prefix"))),
                ];
                self.add_step("link_dir", fields);
                Ok(Value::Nil)
            }
            "link_children" | "symlink_children" => {
                let to = if matches!(arg(1), Value::Nil) { 0 } else { 1 };
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, to, Some("homebrew_prefix"))),
                    ("prefix", text(kw("prefix"))),
                    ("suffix", text(kw("suffix"))),
                ];
                self.add_step("link_children", fields);
                Ok(Value::Nil)
            }
            "write" | "write_file" => {
                let mut content = arg(1).to_s();
                let overwrite = if name == "write" {
                    if !content.ends_with('\n') {
                        content.push('\n');
                    }
                    flag("overwrite", false)
                } else {
                    if flag("append_newline", false) && !content.ends_with('\n') {
                        content.push('\n');
                    }
                    flag("overwrite", true)
                };
                let fields = vec![
                    ("path", path(self)),
                    ("content", Json::String(content)),
                    (
                        "overwrite",
                        if overwrite {
                            Json::Bool(true)
                        } else {
                            Json::Null
                        },
                    ),
                ];
                self.add_step("write", fields);
                Ok(Value::Nil)
            }
            "init_data_dir" => {
                let using = kw("using").map(|v| v.to_s()).unwrap_or_default();
                let using = match using.as_str() {
                    "postgresql" => "postgresql_initdb".to_owned(),
                    "mysql" => "mysql_initialize".to_owned(),
                    "mariadb" => "mariadb_install_db".to_owned(),
                    _ => using,
                };
                let fields = vec![
                    ("path", path(self)),
                    ("using", Json::String(using)),
                    ("locale", text(kw("locale"))),
                ];
                self.add_step("init_data_dir", fields);
                Ok(Value::Nil)
            }
            "compile_gsettings_schemas" => rebuild(self, name, "share/glib-2.0/schemas"),
            "gio_querymodules" | "update_gio_modules_cache" => {
                rebuild(self, "gio_querymodules", "lib/gio/modules")
            }
            "gtk_update_icon_cache" | "update_gtk_icon_cache" => {
                rebuild(self, "gtk_update_icon_cache", "share/icons/hicolor")
            }
            "update_mime_database" => rebuild(self, name, "share/mime"),
            "update_desktop_database" => rebuild(self, name, "share/applications"),
            "gdk_pixbuf_query_loaders" | "update_gdk_pixbuf_loaders_cache" => {
                self.add_step("gdk_pixbuf_query_loaders", Vec::new());
                Ok(Value::Nil)
            }
            "configure_gcc_runtime"
            | "configure_glibc_runtime"
            | "configure_clang_system"
            | "configure_php"
            | "bootstrap_cpython" => {
                self.add_step(name, Vec::new());
                Ok(Value::Nil)
            }
            "bootstrap_pypy" => {
                let fields = vec![("abi_version", text(kw("abi_version")))];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "delete_keychain_certificate" | "delete_keychain_certificates" => {
                let matching = kw(if name == "delete_keychain_certificate" {
                    "matching_certificate"
                } else {
                    "fingerprint_of"
                });
                let matching =
                    matching.map_or(Json::Null, |m| self.path_spec(&m, kw("base"), None, None));
                let fields = vec![
                    ("name", Json::String(arg(0).to_s())),
                    ("matching_certificate", matching),
                ];
                self.add_step("delete_keychain_certificate", fields);
                Ok(Value::Nil)
            }
            "set_permissions" => {
                let fields = vec![
                    ("paths", self.path_specs(&arg(0), kw("base"), default_base)),
                    ("permissions", Json::String(arg(1).to_s())),
                    ("non_recursive", Json::Bool(!flag("recursive", true))),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "set_ownership" => {
                let group = kw("group").map(|g| g.to_s()).filter(|g| g != "staff");
                let fields = vec![
                    ("paths", self.path_specs(&arg(0), kw("base"), default_base)),
                    ("user", text(kw("user"))),
                    ("group", group.map_or(Json::Null, Json::String)),
                    ("non_recursive", Json::Bool(!flag("recursive", true))),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "change_dylib_id" => {
                let fields = vec![
                    (
                        "source",
                        self.path_spec(&arg(0), kw("base"), None, default_source),
                    ),
                    ("id", Json::String(arg(1).to_s())),
                    ("resolve_source", Json::Bool(flag("resolve_source", false))),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "install_gzipped_executable" => {
                let fields = vec![
                    ("source", source(self, 0)),
                    ("target", target(self, 1, None)),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "run" => {
                let strings = |v: Option<Value<'a>>| match v {
                    Some(Value::Array(items)) => Json::Array(
                        items
                            .borrow()
                            .iter()
                            .map(|i| Json::String(i.to_s()))
                            .collect(),
                    ),
                    Some(other) => Json::Array(vec![Json::String(other.to_s())]),
                    None => Json::Array(Vec::new()),
                };
                let env = match kw("env") {
                    Some(Value::Hash(pairs)) => Json::Object(
                        pairs
                            .borrow()
                            .iter()
                            .filter(|(_, v)| !matches!(v, Value::Nil))
                            .map(|(k, v)| (k.to_s(), Json::String(v.to_s())))
                            .collect(),
                    ),
                    _ => Json::Object(Map::new()),
                };
                let optional = |me: &Self, key: &str| {
                    kw(key).map_or(Json::Null, |p| me.path_spec(&p, None, None, default_base))
                };
                let writable = kw("writable_paths").map_or(Json::Array(Vec::new()), |p| {
                    self.path_specs(&p, kw("writable_base"), default_base)
                });
                let fields = vec![
                    ("command", self.path_spec(&arg(0), kw("base"), None, None)),
                    ("args", strings(kw("args"))),
                    ("env", env),
                    ("sudo", Json::Bool(flag("sudo", false))),
                    ("allow_failure", Json::Bool(!flag("must_succeed", true))),
                    ("print_stdout", Json::Bool(flag("print_stdout", false))),
                    ("suppress_stderr", Json::Bool(!flag("print_stderr", true))),
                    ("stdin_path", optional(self, "stdin_path")),
                    ("stdout_path", optional(self, "stdout_path")),
                    ("chdir", optional(self, "chdir")),
                    ("writable_paths", writable),
                    ("network_access", Json::Bool(flag("network_access", false))),
                ];
                self.add_step("run", fields);
                Ok(Value::Nil)
            }
            "terminate_process" => {
                let matching = kw("match")
                    .map(|m| m.to_s())
                    .unwrap_or_else(|| "name".into());
                if matching != "name" && matching != "full" {
                    return Err(invalid(
                        line,
                        "terminate_process match must be :name or :full",
                    ));
                }
                let attempts = match kw("attempts") {
                    Some(Value::Int(n)) if n < 1 => {
                        return Err(invalid(line, "terminate_process attempts must be positive"));
                    }
                    Some(Value::Int(n)) if n != 1 => Json::from(n),
                    _ => Json::Null,
                };
                let notices = match kw("notices") {
                    Some(Value::Array(items)) => Json::Array(
                        items
                            .borrow()
                            .iter()
                            .map(|i| Json::String(i.to_s()))
                            .collect(),
                    ),
                    _ => Json::Array(Vec::new()),
                };
                let fields = vec![
                    ("name", Json::String(arg(0).to_s())),
                    (
                        "match",
                        if matching == "name" {
                            Json::Null
                        } else {
                            Json::String(matching)
                        },
                    ),
                    ("sudo", Json::Bool(flag("sudo", false))),
                    ("attempts", attempts),
                    ("must_succeed", Json::Bool(flag("must_succeed", false))),
                    ("notices", notices),
                    ("failure_message", text(kw("failure_message"))),
                ];
                self.add_step(name, fields);
                Ok(Value::Nil)
            }
            "warn" => {
                self.add_step("warn", vec![("message", Json::String(arg(0).to_s()))]);
                Ok(Value::Nil)
            }
            _ => Err(unsupported(
                line,
                &format!("`{name}` in an install steps block"),
                "the steps of Homebrew's InstallSteps DSL",
            )),
        }
    }
}
