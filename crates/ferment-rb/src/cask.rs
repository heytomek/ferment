//! `cask "token" do ... end` files and their API record.

use std::rc::Rc;

use serde_json::{Map, Value as Json, json};

use crate::interp::{Args, BlockArg, Dsl, Flow, Interp, R, invalid, unsupported};
use crate::parser::parse;
use crate::value::{Scope, Value, compact_blank, compare_macos, macos_release};
use crate::{Arch, Error, ErrorKind, Host};

#[derive(Default)]
pub(crate) struct CaskState {
    token: String,
    found: bool,
    version: Option<String>,
    sha256: Option<Json>,
    url: Option<(String, Json)>,
    names: Vec<String>,
    desc: Option<String>,
    homepage: Option<String>,
    auto_updates: Option<bool>,
    depends_on: Map<String, Json>,
    conflicts_with: Map<String, Json>,
    container: Option<Json>,
    arch: Option<String>,
    os: Option<String>,
    /// `(rank, entry)`; Homebrew sorts artifacts by kind, see `ARTIFACT_RANKS`.
    artifacts: Vec<(usize, Json)>,
    caveats: Vec<String>,
    caveats_rosetta: bool,
    deprecate: Option<Json>,
    disable: Option<Json>,
    flight_blocks: Vec<String>,
    incompatible: bool,
    skip_livecheck: bool,
    /// `livecheck do strategy :extract_plist end`.
    extract_plist: bool,
    no_autobump: Option<Json>,
}

/// Artifact stanzas in Homebrew's install order (`AbstractArtifact#sort_order`).
const ARTIFACT_RANKS: &[(&str, usize)] = &[
    ("preflight", 2),
    ("uninstall_preflight", 2),
    ("uninstall", 3),
    ("generated_script", 4),
    ("installer", 5),
    ("pkg", 6),
    ("app", 7),
    ("app_image", 7),
    ("suite", 7),
    ("artifact", 7),
    ("colorpicker", 7),
    ("prefpane", 7),
    ("qlplugin", 7),
    ("mdimporter", 7),
    ("dictionary", 7),
    ("font", 7),
    ("service", 7),
    ("input_method", 7),
    ("internet_plugin", 7),
    ("keyboard_layout", 7),
    ("audio_unit_plugin", 7),
    ("vst_plugin", 7),
    ("vst3_plugin", 7),
    ("screen_saver", 7),
    ("stage_only", 7),
    ("binary", 8),
    ("command_wrapper", 8),
    ("manpage", 9),
    ("bash_completion", 10),
    ("zsh_completion", 10),
    ("fish_completion", 10),
    ("pwsh_completion", 10),
    ("generate_completions_from_executable", 11),
    ("postflight", 14),
    ("uninstall_postflight", 14),
    ("zap", 15),
];

/// A loaded cask.
#[derive(Debug, Clone)]
pub struct CaskDef {
    token: String,
    record: Json,
    flight_blocks: Vec<String>,
}

impl CaskDef {
    /// The cask in the shape of Homebrew's internal API record (`version`,
    /// `sha256`, `url_args`, `names`, `raw_artifacts`, `raw_caveats`,
    /// `depends_on_args`, ...). Paths use the `$APPDIR` and `$HOMEBREW_PREFIX`
    /// placeholders. `incompatible` is set when the host cannot use the cask.
    pub fn to_api_record(&self) -> Json {
        self.record.clone()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Ruby `preflight`/`postflight`/`uninstall_*flight` blocks. Ferment cannot
    /// run them; `raw_artifacts` lists them as `":empty_block"` like the API does.
    pub fn ruby_blocks(&self) -> &[String] {
        &self.flight_blocks
    }
}

/// Evaluate a cask file for `host`.
pub fn load_cask(source: &str, token: &str, host: &Host) -> Result<CaskDef, Error> {
    let program = parse(source)?;
    let state = CaskState {
        token: token.to_string(),
        ..CaskState::default()
    };
    let mut it = Interp::new(host, token, Dsl::Cask(Box::new(state)), None);
    let scope = Scope::root();
    it.eval_body(&program, &scope)
        .map_err(|f| f.into_error(0))?;
    let Dsl::Cask(st) = &mut it.dsl else {
        unreachable!("cask DSL")
    };
    if !st.found {
        return Err(Error::new(
            ErrorKind::Invalid,
            0,
            format!("the file has no `cask \"{token}\" do ... end` block"),
        ));
    }
    Ok(CaskDef {
        token: token.to_string(),
        record: build_record(st),
        flight_blocks: st.flight_blocks.clone(),
    })
}

fn build_record(st: &mut CaskState) -> Json {
    let mut rec = Map::new();
    // An explicit empty `desc ""` stays "" like brew's.
    for (key, value) in [("desc", &st.desc), ("homepage", &st.homepage)] {
        if let Some(value) = value {
            rec.insert(key.into(), json!(value));
        }
    }
    let mut put = |k: &str, v: Json| {
        if let Some(v) = compact_blank(v, false) {
            rec.insert(k.to_string(), v);
        }
    };
    put("version", json!(st.version));
    put("sha256", st.sha256.clone().unwrap_or(Json::Null));
    if let Some((url, kwargs)) = &st.url {
        put("url_args", json!([url]));
        put("url_kwargs", kwargs.clone());
    }
    put("names", json!(st.names));
    put("auto_updates", json!(st.auto_updates));
    put("depends_on_args", Json::Object(st.depends_on.clone()));
    put(
        "conflicts_with_args",
        Json::Object(st.conflicts_with.clone()),
    );
    put("container_args", st.container.clone().unwrap_or(Json::Null));
    put("deprecate_args", st.deprecate.clone().unwrap_or(Json::Null));
    put("disable_args", st.disable.clone().unwrap_or(Json::Null));
    put(
        "raw_caveats",
        json!(if st.caveats.is_empty() {
            None
        } else {
            Some(st.caveats.join("\n"))
        }),
    );
    put("caveats_rosetta", json!(st.caveats_rosetta));
    if st.skip_livecheck {
        rec.insert("skip_livecheck".into(), json!(true));
    }
    // brew sets these reasons itself (`Cask::DSL#version`, `#livecheck`).
    let implicit = if st.version.as_deref() == Some("latest") {
        Some(json!(":latest_version"))
    } else if st.extract_plist {
        Some(json!(":extract_plist"))
    } else {
        None
    };
    if let Some(because) = st.no_autobump.clone().or(implicit) {
        rec.insert("no_autobump_message".into(), because);
    }
    st.artifacts.sort_by_key(|(rank, _)| *rank);
    rec.insert(
        "raw_artifacts".into(),
        Json::Array(st.artifacts.iter().map(|(_, e)| e.clone()).collect()),
    );
    // Like `Cask#platform_supported?`: no version, url or sha256 for this host.
    if st.incompatible
        || st.url.is_none()
        || st.sha256.as_ref().is_none_or(Json::is_null)
        || st.version.is_none()
    {
        rec.insert("incompatible".into(), json!(true));
    }
    Json::Object(rec)
}

/// `">= :ventura"` (legacy) or `:ventura` as the API's macOS requirement.
fn macos_requirement<'a>(v: &Value<'a>) -> Json {
    match v {
        Value::Str(s) => {
            let s = s.trim();
            let (op, rest) = s.split_once(' ').unwrap_or(("", s));
            let sym = rest.trim().trim_start_matches(':');
            match op {
                ">=" | "<=" => json!(format!(":{sym}")),
                "" if !s.starts_with(':') => json!(s),
                _ => json!([format!(":{sym}")]),
            }
        }
        Value::Array(a) => Json::Array(a.borrow().iter().map(Value::to_json).collect()),
        other => other.to_json(),
    }
}

impl<'a> Interp<'a> {
    fn cstate(&mut self) -> &mut CaskState {
        match &mut self.dsl {
            Dsl::Cask(s) => s,
            _ => unreachable!("cask state outside a cask"),
        }
    }

    pub(crate) fn cask_fn(
        &mut self,
        name: &str,
        args: &mut Args<'a>,
        line: usize,
    ) -> Option<R<'a>> {
        let r: Result<Option<Value<'a>>, Flow<'a>> = (|| {
            let arg0 = args.pos.first().cloned();
            let text0 = |me: &Self| -> Result<String, Flow<'a>> {
                match &arg0 {
                    Some(v) => me.text(v, line, &format!("the argument of `{name}`")),
                    None => Err(invalid(line, format!("`{name}` needs an argument"))),
                }
            };
            if let Some(flight) = self.flight.clone()
                && let Some(value) = self.flight_fn(&flight, name, args, line)?
            {
                return Ok(Some(value));
            }
            match name {
                "cask" => {
                    let t = text0(self)?;
                    let st = self.cstate();
                    if st.found {
                        return Err(invalid(
                            line,
                            "a cask file may contain only one `cask` block",
                        ));
                    }
                    if t != st.token {
                        return Err(invalid(
                            line,
                            format!(
                                "the file defines the cask `{t}`, but it was loaded as `{}`. Rename the file to `{t}.rb`",
                                st.token
                            ),
                        ));
                    }
                    st.found = true;
                    let Some(blk) = args.block.take() else {
                        return Err(invalid(line, "`cask` needs a `do ... end` block"));
                    };
                    self.yield_block(&blk, Vec::new(), line)?;
                }
                "version" => match &arg0 {
                    None => {
                        return Ok(Some(Value::Version(Rc::from(
                            self.cstate().version.clone().unwrap_or_default().as_str(),
                        ))));
                    }
                    Some(Value::Sym(s)) if &**s == "latest" => {
                        self.cstate().version = Some("latest".into())
                    }
                    Some(v) => {
                        let t = self.text(v, line, "`version`")?;
                        self.cstate().version = Some(t);
                    }
                },
                "sha256" => {
                    let value = match &arg0 {
                        Some(Value::Sym(s)) if &**s == "no_check" => json!(":no_check"),
                        Some(v) => json!(self.text(v, line, "`sha256`")?),
                        None if args.kw.is_none() => {
                            return Ok(Some(
                                self.cstate().sha256.as_ref().map_or(Value::Nil, |s| {
                                    Value::str(s.as_str().unwrap_or_default())
                                }),
                            ));
                        }
                        None => {
                            let keys: &[&str] = match (self.is_mac(), self.is_arm()) {
                                (true, true) => &["arm"],
                                (true, false) => &["x86_64", "intel"],
                                (false, true) => &["arm64_linux"],
                                (false, false) => &["x86_64_linux"],
                            };
                            match keys.iter().find_map(|k| args.kw(k)) {
                                Some(v) => json!(self.text(&v, line, "`sha256`")?),
                                None => Json::Null,
                            }
                        }
                    };
                    self.cstate().sha256 = Some(value);
                }
                "url" => {
                    let u = text0(self)?;
                    let mut kwargs = Map::new();
                    for (k, v) in args.kw_pairs() {
                        let k = k.to_s();
                        if k != "verified" {
                            kwargs.insert(format!(":{k}"), v.to_json());
                        }
                    }
                    self.cstate().url = Some((u, Json::Object(kwargs)));
                }
                "name" => {
                    if arg0.is_none() {
                        let names = self.cstate().names.clone();
                        return Ok(Some(Value::array(
                            names.into_iter().map(Value::str).collect(),
                        )));
                    }
                    for v in &args.pos {
                        let n = self.text(v, line, "`name`")?;
                        self.cstate().names.push(n);
                    }
                }
                "desc" | "homepage" => {
                    let t = text0(self)?;
                    let st = self.cstate();
                    if name == "desc" {
                        st.desc = Some(t)
                    } else {
                        st.homepage = Some(t)
                    }
                }
                "auto_updates" => {
                    self.cstate().auto_updates = Some(arg0.is_some_and(|v| v.truthy()))
                }
                "depends_on" => self.cask_depends_on(args, line)?,
                "conflicts_with" => {
                    for (k, v) in args.kw_pairs() {
                        let list = match &v {
                            Value::Array(a) => {
                                Json::Array(a.borrow().iter().map(Value::to_json).collect())
                            }
                            other => json!([other.to_json()]),
                        };
                        self.cstate()
                            .conflicts_with
                            .insert(format!(":{}", k.to_s()), list);
                    }
                }
                "container" => {
                    let v = args.kw.as_ref().map_or(Json::Null, Value::to_json);
                    self.cstate().container = Some(v);
                }
                "arch" | "os" => {
                    if args.kw.is_none() {
                        let st = self.cstate();
                        let v = if name == "arch" {
                            st.arch.clone()
                        } else {
                            st.os.clone()
                        };
                        return Ok(Some(v.map_or(Value::Nil, Value::str)));
                    }
                    let key = match name {
                        "arch" => {
                            if self.is_arm() {
                                "arm"
                            } else {
                                "intel"
                            }
                        }
                        _ => {
                            if self.is_mac() {
                                "macos"
                            } else {
                                "linux"
                            }
                        }
                    };
                    let v = args.kw(key).map(|v| v.to_s());
                    let st = self.cstate();
                    if name == "arch" {
                        st.arch = v
                    } else {
                        st.os = v
                    }
                }
                "appdir" => return Ok(Some(Value::path("$APPDIR"))),
                "token" => return Ok(Some(Value::str(self.cstate().token.clone()))),
                "caskroom_path" | "staged_path" => {
                    let st = self.cstate();
                    let mut p = format!("$HOMEBREW_PREFIX/Caskroom/{}", st.token);
                    if name == "staged_path" {
                        p.push('/');
                        p.push_str(st.version.as_deref().unwrap_or(""));
                    }
                    return Ok(Some(Value::path(p)));
                }
                "deprecate!" | "disable!" => {
                    let v = args.kw.as_ref().map_or_else(|| json!({}), Value::to_json);
                    let st = self.cstate();
                    if name == "deprecate!" {
                        st.deprecate = Some(v)
                    } else {
                        st.disable = Some(v)
                    }
                }
                "caveats" => {
                    if let Some(blk) = args.block.take() {
                        let v = self.yield_block(&blk, Vec::new(), line)?;
                        if let Value::Str(s) = v {
                            self.cstate().caveats.push(format!("{}\n", s.trim_end()));
                        }
                    }
                    for v in &args.pos {
                        let s = v.to_s();
                        self.cstate().caveats.push(format!("{}\n", s.trim_end()));
                    }
                }
                "requires_rosetta" => {
                    self.cstate().caveats_rosetta = true;
                    return Ok(Some(Value::sym("built_in_caveat")));
                }
                "livecheck" => {
                    // Only `skip` matters (`skip_livecheck` in `info --json=v2`).
                    if let Some(BlockArg::Closure(c)) = &args.block {
                        let calls = |wanted: &str| {
                            c.body.iter().any(|node| {
                                matches!(&node.kind, crate::ast::Kind::Call { recv: None, name, args, .. }
                                    if name == wanted
                                        && (wanted != "strategy"
                                            || matches!(args.first().map(|a| &a.kind), Some(crate::ast::Kind::Sym(s)) if s == "extract_plist")))
                            })
                        };
                        let st = self.cstate();
                        st.skip_livecheck |= calls("skip");
                        st.extract_plist |= calls("strategy");
                    }
                }
                "no_autobump!" => {
                    let because = args.kw("because").map(|v| v.to_json());
                    self.cstate().no_autobump = Some(because.unwrap_or(Json::Null));
                }
                "appcast" | "auto_updates?" => {}
                "language" => {
                    return Err(unsupported(
                        line,
                        "`language` blocks in casks",
                        "casks without per-language downloads",
                    ));
                }
                "preflight" | "postflight" | "uninstall_preflight" | "uninstall_postflight" => {
                    if self.wanted_block.as_deref() == Some(name)
                        && let Some(BlockArg::Closure(block)) = args.block.take()
                    {
                        self.captured_blocks.push(block);
                    }
                    let rank = ARTIFACT_RANKS
                        .iter()
                        .find(|(k, _)| *k == name)
                        .map_or(7, |(_, r)| *r);
                    let st = self.cstate();
                    st.flight_blocks.push(name.to_string());
                    st.artifacts
                        .push((rank, json!([format!(":{name}"), ":empty_block"])));
                }
                "preflight_steps"
                | "postflight_steps"
                | "uninstall_preflight_steps"
                | "uninstall_postflight_steps" => {
                    let Some(blk) = args.block.take() else {
                        return Err(unsupported(
                            line,
                            &format!("`{name}` without a block"),
                            &format!("`{name} do ... end`"),
                        ));
                    };
                    let steps = self.collect_steps(&blk, crate::steps::CASK_DEFAULTS, line)?;
                    // brew's `AbstractArtifact.sort_order`.
                    let rank = match name {
                        "preflight_steps" => 0,
                        "uninstall_preflight_steps" => 1,
                        "postflight_steps" => 12,
                        _ => 13,
                    };
                    self.cstate().artifacts.push((
                        rank,
                        json!([format!(":{name}"), {":steps": crate::steps::cask_keys(Json::Array(steps))}]),
                    ));
                }
                _ => {
                    let Some(rank) = ARTIFACT_RANKS
                        .iter()
                        .find(|(k, _)| *k == name)
                        .map(|(_, r)| *r)
                    else {
                        return Ok(None);
                    };
                    let mut entry = vec![json!(format!(":{name}"))];
                    // `zap :not_required` is an empty stanza in brew's API.
                    let not_required = name == "zap"
                        && matches!(args.pos.as_slice(), [Value::Sym(s)] if &**s == "not_required");
                    if let Some(a) = compact_blank(
                        Json::Array(args.pos.iter().map(Value::to_json).collect()),
                        true,
                    )
                    .filter(|_| !not_required)
                    {
                        entry.push(a);
                    }
                    let mut kw = args.kw.as_ref().map_or_else(|| json!({}), Value::to_json);
                    if name == "generate_completions_from_executable"
                        && let Json::Object(m) = &mut kw
                        && !m.contains_key(":shells")
                    {
                        let format = m
                            .get(":shell_parameter_format")
                            .and_then(Json::as_str)
                            .unwrap_or("");
                        let mut shells = vec![":bash", ":zsh", ":fish"];
                        if matches!(format, ":cobra" | ":typer") {
                            shells.push(":pwsh");
                        }
                        m.insert(":shells".into(), json!(shells));
                    }
                    if let Some(k) = compact_blank(kw, true) {
                        entry.push(k);
                    }
                    self.cstate().artifacts.push((rank, Json::Array(entry)));
                }
            }
            Ok(Some(Value::Nil))
        })();
        r.transpose()
    }

    fn cask_depends_on(&mut self, args: &Args<'a>, line: usize) -> Result<(), Flow<'a>> {
        for v in &args.pos {
            match v {
                Value::Sym(s) if &**s == "macos" => {
                    if !self.is_mac() {
                        self.cstate().incompatible = true;
                    }
                    self.cstate()
                        .depends_on
                        .insert(":macos".into(), json!(":any"));
                }
                Value::Sym(s) if &**s == "linux" => {
                    if self.is_mac() {
                        self.cstate().incompatible = true;
                    }
                    self.cstate()
                        .depends_on
                        .insert(":linux".into(), json!(":any"));
                }
                other => {
                    return Err(invalid(
                        line,
                        format!(
                            "`depends_on {}` is not valid in a cask; use `:macos`, `:linux` or keyword arguments",
                            other.inspect()
                        ),
                    ));
                }
            }
        }
        for (k, v) in args.kw_pairs() {
            let key = k.to_s();
            match key.as_str() {
                "macos" | "maximum_macos" => {
                    let req = macos_requirement(&v);
                    if self.is_mac() {
                        let want = req
                            .as_str()
                            .and_then(|s| macos_release(s.trim_start_matches(':')));
                        if let (Some(want), Some(current)) = (want, self.host.macos_version) {
                            let ok = if key == "macos" {
                                compare_macos(current, want).is_ge()
                            } else {
                                compare_macos(current, want).is_le()
                            };
                            if !ok {
                                self.cstate().incompatible = true;
                            }
                        }
                    } else {
                        self.cstate().incompatible = true;
                    }
                    self.cstate().depends_on.insert(format!(":{key}"), req);
                }
                "formula" | "cask" => {
                    let items: Vec<Json> = match &v {
                        Value::Array(a) => a.borrow().iter().map(Value::to_json).collect(),
                        other => vec![other.to_json()],
                    };
                    let st = self.cstate();
                    let entry = st
                        .depends_on
                        .entry(format!(":{key}"))
                        .or_insert_with(|| json!([]));
                    if let Json::Array(list) = entry {
                        list.extend(items);
                    }
                }
                "arch" => {
                    let want = match &v {
                        Value::Array(a) => a.borrow().first().map(Value::to_s).unwrap_or_default(),
                        other => other.to_s(),
                    };
                    let (sym, ok) = match want.as_str() {
                        "arm64" | "arm" => (":arm64", self.host.arch == Arch::Arm64),
                        _ => (":intel", self.host.arch == Arch::X86_64),
                    };
                    if !ok {
                        self.cstate().incompatible = true;
                    }
                    self.cstate().depends_on.insert(":arch".into(), json!(sym));
                }
                _ => {
                    self.cstate()
                        .depends_on
                        .insert(format!(":{key}"), v.to_json());
                }
            }
        }
        Ok(())
    }
}

/// Where a cask's flight block runs (brew's `DSL::Preflight`/`Postflight`
/// context).
#[derive(Debug, Clone)]
pub struct FlightContext {
    /// `Caskroom/<token>/<version>`.
    pub staged_path: std::path::PathBuf,
    /// `Caskroom/<token>`.
    pub caskroom_path: std::path::PathBuf,
    pub appdir: std::path::PathBuf,
    pub homebrew_prefix: std::path::PathBuf,
    pub version: String,
    pub verbose: bool,
    /// The whole environment of the block's commands and `ENV`; the process
    /// environment is not inherited.
    pub env: Vec<(String, String)>,
}

/// Run the cask's `preflight`, `postflight`, `uninstall_preflight` or
/// `uninstall_postflight` blocks (all of that kind, in order). Returns
/// whether the cask has such a block.
pub fn run_cask_flight(
    source: &str,
    token: &str,
    host: &Host,
    which: &str,
    ctx: &FlightContext,
) -> Result<bool, Error> {
    let program = parse(source)?;
    let install = crate::InstallContext {
        name: token.to_owned(),
        version: ctx.version.clone(),
        keg: ctx.staged_path.clone(),
        homebrew_prefix: ctx.homebrew_prefix.clone(),
        cellar: ctx.homebrew_prefix.join("Cellar"),
        build_dir: ctx.staged_path.clone(),
        env: ctx.env.clone(),
        verbose: ctx.verbose,
        prebuilt_only: false,
        clean_env: true,
        resources: Vec::new(),
    };
    let state = CaskState {
        token: token.to_string(),
        ..CaskState::default()
    };
    let mut it = Interp::new(host, token, Dsl::Cask(Box::new(state)), Some(&install));
    it.wanted_block = Some(which.to_owned());
    it.eval_body(&program, &Scope::root())
        .map_err(|f| f.into_error(0))?;
    // A cask may have several blocks of one kind; they run in order.
    let blocks = std::mem::take(&mut it.captured_blocks);
    if blocks.is_empty() {
        return Ok(false);
    }
    it.flight = Some(ctx.clone());
    for block in blocks {
        let line = block.line;
        it.yield_block(&BlockArg::Closure(block), Vec::new(), line)
            .map_err(|f| f.into_error(line))?;
    }
    Ok(true)
}

impl<'a> Interp<'a> {
    /// brew's flight block helpers: `staged_path`, `appdir`, `caskroom_path`,
    /// `system_command`, `system`, `set_permissions`.
    fn flight_fn(
        &mut self,
        flight: &FlightContext,
        name: &str,
        args: &mut Args<'a>,
        line: usize,
    ) -> Result<Option<Value<'a>>, Flow<'a>> {
        Ok(Some(match name {
            "staged_path" => Value::path(flight.staged_path.clone()),
            "caskroom_path" => Value::path(flight.caskroom_path.clone()),
            "appdir" => Value::path(flight.appdir.clone()),
            "token" => Value::str(&self.name),
            "system_command" | "system_command!" => {
                let executable = args.pos.first().map(Value::to_s).ok_or_else(|| {
                    invalid(line, format!("`{name}` needs the program to run, for example `{name} \"/usr/bin/xattr\", args: [...]`"))
                })?;
                let mut command: Vec<Value<'a>> = Vec::new();
                if args.kw("sudo").is_some_and(|v| v.truthy()) {
                    command.extend([
                        Value::str("/usr/bin/sudo"),
                        Value::str("-E"),
                        Value::str("--"),
                    ]);
                }
                command.push(Value::str(executable.as_str()));
                if let Some(Value::Array(items)) = args.kw("args") {
                    command.extend(items.borrow().iter().map(|v| Value::str(v.to_s())));
                }
                let env: Vec<(String, String)> = match args.kw("env") {
                    Some(Value::Hash(pairs)) => pairs
                        .borrow()
                        .iter()
                        .map(|(k, v)| (k.to_s(), v.to_s()))
                        .collect(),
                    _ => Vec::new(),
                };
                let (stdout, ok) = self.run_command(&command, &env, true, line)?;
                let must_succeed = name == "system_command!"
                    || args.kw("must_succeed").is_some_and(|v| v.truthy());
                if !ok && must_succeed {
                    let shown: Vec<String> = command.iter().map(Value::to_s).collect();
                    return Err(crate::interp::fail(
                        ErrorKind::Command,
                        line,
                        format!("`{}` failed", shown.join(" ")),
                    ));
                }
                if args.kw("print_stdout").is_some_and(|v| v.truthy()) {
                    print!("{stdout}");
                }
                crate::interp::system_command_result(stdout, ok)
            }
            "set_permissions" => {
                let paths: Vec<Value<'a>> = match args.pos.first() {
                    Some(Value::Array(items)) => items.borrow().clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                let mode = args.pos.get(1).map(Value::to_s).unwrap_or_default();
                let mut command = vec![
                    Value::str("/bin/chmod"),
                    Value::str("-R"),
                    Value::str("--"),
                    Value::str(mode.as_str()),
                ];
                command.extend(paths.into_iter().map(|p| Value::str(p.to_s())));
                let (_, ok) = self.run_command(&command, &[], false, line)?;
                if !ok {
                    return Err(crate::interp::fail(
                        ErrorKind::Command,
                        line,
                        format!("`chmod -R {mode}` failed in a cask flight block"),
                    ));
                }
                Value::Nil
            }
            "system" => {
                let (_, ok) = self.run_command(&args.all(), &[], false, line)?;
                Value::Bool(ok)
            }
            _ => return Ok(None),
        }))
    }
}
