//! Tree-walking evaluator: scopes, calls, blocks and the methods of the
//! built-in value types. The formula, cask and Brewfile DSLs live in their own
//! modules and hook in through [`Interp::call_fn`].

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::ast::{Kind, Node, Param};
use crate::brewfile::BrewfileState;
use crate::cask::CaskState;
use crate::formula::{BottleState, FormulaState, ServiceState};
use crate::value::{Closure, Scope, Shared, Value, compare_macos, compare_versions, macos_release};
use crate::{Arch, Error, ErrorKind, Host, InstallContext, Os};

pub(crate) enum Flow<'a> {
    Err(Error),
    Return(Value<'a>),
    Next(Value<'a>),
    Break(Value<'a>),
}

impl From<Error> for Flow<'_> {
    fn from(e: Error) -> Self {
        Flow::Err(e)
    }
}

impl Flow<'_> {
    /// Turn control flow that escaped to the top level into an error.
    pub(crate) fn into_error(self, line: usize) -> Error {
        match self {
            Flow::Err(e) => e,
            Flow::Return(_) => Error::new(ErrorKind::Invalid, line, "`return` outside of a method"),
            Flow::Next(_) => Error::new(ErrorKind::Invalid, line, "`next` outside of a block"),
            Flow::Break(_) => Error::new(ErrorKind::Invalid, line, "`break` outside of a block"),
        }
    }
}

pub(crate) type R<'a> = Result<Value<'a>, Flow<'a>>;

const SUFFIX: &str = "This version of ferment cannot install it yet; update with `fm self-update`, or report the construct";

pub(crate) fn unsupported<'a>(line: usize, what: &str, supported: &str) -> Flow<'a> {
    let sup = if supported.is_empty() {
        String::new()
    } else {
        format!(" (supported: {supported})")
    };
    Flow::Err(Error::new(
        ErrorKind::Unsupported,
        line,
        format!("{what} is not supported by ferment's Ruby subset{sup}. {SUFFIX}"),
    ))
}

pub(crate) fn invalid<'a>(line: usize, message: impl Into<String>) -> Flow<'a> {
    Flow::Err(Error::new(ErrorKind::Invalid, line, message))
}

pub(crate) fn fail<'a>(kind: ErrorKind, line: usize, message: impl Into<String>) -> Flow<'a> {
    Flow::Err(Error::new(kind, line, message))
}

#[derive(Clone)]
pub(crate) enum BlockArg<'a> {
    Closure(Rc<Closure<'a>>),
    /// `&:name`
    Sym(Rc<str>),
}

#[derive(Default)]
pub(crate) struct Args<'a> {
    pub pos: Vec<Value<'a>>,
    /// Trailing `key: value` / `"a" => b` arguments written without braces.
    pub kw: Option<Value<'a>>,
    pub block: Option<BlockArg<'a>>,
}

impl<'a> Args<'a> {
    pub(crate) fn kw(&self, name: &str) -> Option<Value<'a>> {
        self.kw.as_ref().and_then(|h| h.kw(name))
    }

    /// The `(key, value)` pairs of the keyword hash.
    pub(crate) fn kw_pairs(&self) -> Vec<(Value<'a>, Value<'a>)> {
        match &self.kw {
            Some(Value::Hash(h)) => h.borrow().clone(),
            _ => Vec::new(),
        }
    }

    /// Positional arguments with the keyword hash appended, as Ruby passes
    /// them to a method without keyword parameters.
    pub(crate) fn all(&self) -> Vec<Value<'a>> {
        let mut v = self.pos.clone();
        if let Some(kw) = &self.kw {
            v.push(kw.clone());
        }
        v
    }
}

#[derive(Clone)]
pub(crate) enum Method<'a> {
    Def(&'a [Param], &'a [Node]),
    Proc(Rc<Closure<'a>>),
    /// `attr_reader`: returns the instance variable.
    Reader(Rc<str>),
    /// `attr_writer`: sets the instance variable.
    Writer(Rc<str>),
}

/// An instance of a class the formula's files define.
pub(crate) struct Object<'a> {
    pub class: String,
    pub ivars: std::cell::RefCell<HashMap<String, Value<'a>>>,
}

/// What `self` is while code runs: it decides what `self` returns and where
/// an unqualified call looks first.
#[derive(Clone)]
pub(crate) enum Receiver<'a> {
    /// The formula: its methods first, then its class methods.
    Formula,
    /// A class method of the formula (`def self.x`, `class << self`): `name`
    /// is the class name; class methods first, then methods.
    FormulaClass,
    /// A module function (`M.x`) or a class method of a helper class: `self`
    /// is that module or class; its functions first, then the formula's.
    Module(Rc<str>),
    /// A method of an object of a helper class: its methods first, then the
    /// formula's.
    Object(Rc<Object<'a>>),
}

/// Where a `def` or `attr_*` that runs now puts the method.
pub(crate) enum DefTarget {
    /// The formula's methods; `def self.x` makes a class method.
    Formula,
    /// Inside the formula's `class << self`: class methods.
    FormulaClass,
    /// A module or helper class body: instance methods, for `include` and
    /// for objects; `def self.x` makes a module function.
    Module(String),
    /// Inside `class << self` of a module or helper class: module functions.
    ModuleFunctions(String),
}

/// A class of the formula file or of a file it requires.
#[derive(Clone)]
pub(crate) struct ClassDef<'a> {
    pub superclass: Option<String>,
    pub body: &'a [Node],
    /// The file that defines it, for `__dir__` in its body.
    pub file: PathBuf,
}

pub(crate) enum Dsl<'a> {
    Formula(Box<FormulaState<'a>>),
    Cask(Box<CaskState>),
    Brewfile(BrewfileState),
}

/// A DSL block that is being evaluated and collects its own stanzas.
pub(crate) enum Collector {
    None,
    Service(ServiceState),
    Bottle(BottleState),
    Steps(crate::steps::StepsState),
    /// `url`, `sha256`, `directory` and `apply` inside `patch do ... end`.
    Patch(serde_json::Map<String, serde_json::Value>),
    /// `url`, `sha256` and `version` inside `resource "name" do ... end`.
    Resource(crate::ResourceSpec),
}

pub(crate) struct Interp<'a> {
    pub host: &'a Host,
    pub install: Option<&'a InstallContext>,
    /// `HOMEBREW_PREFIX`, or the `$HOMEBREW_PREFIX` placeholder while loading.
    pub prefix: PathBuf,
    pub cellar: PathBuf,
    /// Formula name or cask token.
    pub name: String,
    /// Working directory for relative paths and commands during install.
    pub cwd: PathBuf,
    /// `ENV[...] = ...` assignments, applied to later commands.
    pub env: Vec<(String, String)>,
    pub methods: HashMap<String, Method<'a>>,
    pub consts: HashMap<String, Value<'a>>,
    pub ivars: HashMap<String, Value<'a>>,
    /// Compiled regular expressions by Ruby source.
    pub regex_cache: HashMap<String, Rc<regex::Regex>>,
    pub dsl: Dsl<'a>,
    pub collector: Collector,
    depth: usize,
    /// The Ruby file being evaluated (`__FILE__`); empty when unknown.
    pub file: PathBuf,
    /// Files of the tap that the formula requires, parsed with it.
    pub files: Vec<(PathBuf, &'a [Node])>,
    loaded: Vec<PathBuf>,
    /// Classes defined so far, by name.
    pub classes: HashMap<String, ClassDef<'a>>,
    /// The formula's class name (`Formulary.class_s`) when the main file
    /// defines it; else the main file's class that descends from Formula.
    pub formula_class: Option<String>,
    /// Class methods (`def self.x`, `class << self`).
    pub smethods: HashMap<String, Method<'a>>,
    /// Where `def` puts methods.
    def_target: DefTarget,
    /// Module functions (`def self.x` in a module), by module.
    module_functions: HashMap<String, HashMap<String, Method<'a>>>,
    /// Instance methods of modules, for `include` and `extend`, and of
    /// classes that do not descend from Formula, for their instances.
    module_methods: HashMap<String, Vec<(String, Method<'a>)>>,
    /// What `self` is; set only by `call_as`.
    pub(crate) receiver: Receiver<'a>,
    /// Helper classes whose body failed, with the reason.
    class_errors: HashMap<String, String>,
    /// A cask flight block to keep while the cask is evaluated, and the
    /// block once seen.
    pub wanted_block: Option<String>,
    pub captured_blocks: Vec<Rc<Closure<'a>>>,
    /// A cask flight block runs: brew's flight helpers are available.
    pub flight: Option<crate::FlightContext>,
    /// A base class body of the formula runs: its formula stanzas set the
    /// base class's own state in brew, which the formula does not inherit.
    ancestor_body: bool,
    /// Definitions a later `def` of the same name replaced, for `super`.
    supers: HashMap<String, Vec<Method<'a>>>,
    /// The running methods: name, `super` depth and positional arguments.
    super_stack: Vec<(String, usize, Vec<Value<'a>>)>,
    pending_super_level: Option<usize>,
}

const STRING_METHODS: &str = "to_s, to_sym, to_i, to_f, length, size, empty?, include?, start_with?, end_with?, sub, gsub, split, strip, lstrip, rstrip, chomp, delete_prefix, delete_suffix, downcase, upcase, capitalize, tr, lines, each_line, chars, +, *, %, ==, <=>, [], index, reverse, ljust, rjust, match?, present?, blank?";
const ARRAY_METHODS: &str = "length, size, count, empty?, any?, all?, none?, first, last, each, each_with_index, map, flat_map, filter_map, select, reject, find, find_index, index, include?, join, flatten, compact, uniq, sort, sort_by, reverse, take, drop, min, max, sum, inject, +, -, &, |, <<, push, concat, delete, [], dig, to_a, to_h, zip";
const HASH_METHODS: &str = "[], []=, fetch, key?, include?, keys, values, values_at, each, each_pair, map, select, reject, find, any?, empty?, length, size, merge, dig, to_h, to_a, transform_values, transform_keys, delete, slice, except, compact, filter_map";

impl<'a> Interp<'a> {
    pub(crate) fn new(
        host: &'a Host,
        name: &str,
        dsl: Dsl<'a>,
        install: Option<&'a InstallContext>,
    ) -> Self {
        let (prefix, cellar, cwd, env) = match install {
            Some(ctx) => (
                ctx.homebrew_prefix.clone(),
                ctx.cellar.clone(),
                ctx.build_dir.clone(),
                ctx.env.clone(),
            ),
            None => (
                PathBuf::from("$HOMEBREW_PREFIX"),
                PathBuf::from("$HOMEBREW_CELLAR"),
                PathBuf::new(),
                Vec::new(),
            ),
        };
        Interp {
            host,
            install,
            prefix,
            cellar,
            name: name.to_string(),
            cwd,
            env,
            methods: HashMap::new(),
            consts: HashMap::new(),
            ivars: HashMap::new(),
            regex_cache: HashMap::new(),
            dsl,
            collector: Collector::None,
            depth: 0,
            file: PathBuf::new(),
            files: Vec::new(),
            loaded: Vec::new(),
            classes: HashMap::new(),
            formula_class: None,
            smethods: HashMap::new(),
            def_target: DefTarget::Formula,
            module_functions: HashMap::new(),
            module_methods: HashMap::new(),
            receiver: Receiver::Formula,
            class_errors: HashMap::new(),
            wanted_block: None,
            captured_blocks: Vec::new(),
            flight: None,
            ancestor_body: false,
            supers: HashMap::new(),
            super_stack: Vec::new(),
            pending_super_level: None,
        }
    }

    pub(crate) fn is_mac(&self) -> bool {
        self.host.os == Os::Macos
    }

    pub(crate) fn is_arm(&self) -> bool {
        self.host.arch == Arch::Arm64
    }

    /// Whether `on_<name>` applies on this host. `None` if `name` is not an
    /// `on_*` condition.
    pub(crate) fn on_condition(
        &self,
        name: &str,
        args: &Args<'a>,
        line: usize,
    ) -> Result<Option<bool>, Flow<'a>> {
        let Some(cond) = name.strip_prefix("on_") else {
            return Ok(None);
        };
        let yes = match cond {
            "macos" => self.is_mac(),
            "linux" => !self.is_mac(),
            "arm" => self.is_arm(),
            "intel" => !self.is_arm(),
            "system" => {
                let mut yes = false;
                for v in &args.pos {
                    match v {
                        Value::Sym(s) if &**s == "linux" => yes |= !self.is_mac(),
                        Value::Sym(s) if &**s == "macos" => yes |= self.is_mac(),
                        _ => {}
                    }
                }
                if let Some(Value::Sym(spec)) = args.kw("macos") {
                    let (release, or) = match spec.strip_suffix("_or_newer") {
                        Some(r) => (r.to_string(), Some("or_newer")),
                        None => match spec.strip_suffix("_or_older") {
                            Some(r) => (r.to_string(), Some("or_older")),
                            None => (spec.to_string(), None),
                        },
                    };
                    yes |= self.macos_condition(&release, or, line)?;
                }
                yes
            }
            release => {
                if macos_release(release).is_none() {
                    return Ok(None);
                }
                let or = match args.pos.first() {
                    Some(Value::Sym(s)) => Some(match &**s {
                        "or_newer" => "or_newer",
                        "or_older" => "or_older",
                        other => {
                            return Err(invalid(
                                line,
                                format!(
                                    "`on_{release} :{other}` is not valid; use `:or_newer`, `:or_older` or no argument"
                                ),
                            ));
                        }
                    }),
                    _ => None,
                };
                self.macos_condition(release, or, line)?
            }
        };
        Ok(Some(yes))
    }

    fn macos_condition(
        &self,
        release: &str,
        or: Option<&str>,
        line: usize,
    ) -> Result<bool, Flow<'a>> {
        let Some(base) = macos_release(release) else {
            return Err(invalid(
                line,
                format!("`{release}` is not a macOS release name Homebrew knows"),
            ));
        };
        if !self.is_mac() {
            return Ok(false);
        }
        // Like Homebrew, an unknown macOS version counts as the oldest one.
        let current = self.host.macos_version.unwrap_or((0, 0));
        let ord = compare_macos(current, base);
        Ok(match or {
            Some("or_newer") => ord.is_ge(),
            Some("or_older") => ord.is_le(),
            _ => ord.is_eq(),
        })
    }

    pub(crate) fn text(&self, v: &Value<'a>, line: usize, what: &str) -> Result<String, Flow<'a>> {
        v.as_text().ok_or_else(|| {
            invalid(
                line,
                format!(
                    "{what} must be a string, but the file passed {} `{}`",
                    v.type_name(),
                    v.inspect()
                ),
            )
        })
    }

    // ----- evaluation -----

    pub(crate) fn eval_body(&mut self, body: &'a [Node], scope: &Shared<Scope<'a>>) -> R<'a> {
        let mut last = Value::Nil;
        for n in body {
            last = self.eval(n, scope)?;
        }
        Ok(last)
    }

    pub(crate) fn eval(&mut self, n: &'a Node, scope: &Shared<Scope<'a>>) -> R<'a> {
        let line = n.line;
        match &n.kind {
            Kind::Nil => Ok(Value::Nil),
            Kind::True => Ok(Value::Bool(true)),
            Kind::False => Ok(Value::Bool(false)),
            Kind::SelfRef => Ok(match &self.receiver {
                Receiver::Formula | Receiver::FormulaClass => Value::SelfObj,
                Receiver::Module(module) => Value::Class(module.clone()),
                Receiver::Object(obj) => Value::Object(obj.clone()),
            }),
            Kind::Int(i) => Ok(Value::Int(*i)),
            Kind::Float(f) => Ok(Value::Float(*f)),
            Kind::Str(s) => Ok(Value::str(s)),
            Kind::Interp(parts) => Ok(Value::str(self.interpolate(parts, scope)?)),
            Kind::Sym(s) => Ok(Value::sym(s)),
            Kind::DSym(parts) => Ok(Value::sym(self.interpolate(parts, scope)?)),
            Kind::Regex(parts) => Ok(Value::Regex(Rc::from(
                self.interpolate(parts, scope)?.as_str(),
            ))),
            Kind::Array(items) => {
                let args = self.eval_args(items, scope)?;
                Ok(Value::array(args.all()))
            }
            Kind::Hash { pairs, .. } => self.eval_hash(pairs, scope),
            Kind::Var(name) => Ok(Scope::get(scope, name).unwrap_or(Value::Nil)),
            Kind::IVar(name) => Ok(self.ivars.get(name).cloned().unwrap_or(Value::Nil)),
            Kind::Const {
                scope: cscope,
                name,
            } => {
                let parent = match cscope {
                    Some(s) => Some(self.eval(s, scope)?),
                    None => None,
                };
                self.constant(parent, name, line)
            }
            Kind::Call {
                recv,
                name,
                args,
                block,
                safe_nav,
            } => {
                if recv.is_none()
                    && args.is_empty()
                    && block.is_none()
                    && let Some(v) = Scope::get(scope, name)
                {
                    return Ok(v);
                }
                let recv = match recv {
                    Some(r) => Some(self.eval(r, scope)?),
                    None => None,
                };
                if *safe_nav && matches!(recv, Some(Value::Nil)) {
                    return Ok(Value::Nil);
                }
                let mut call_args = self.eval_args(args, scope)?;
                if let Some(b) = block {
                    call_args.block = Some(BlockArg::Closure(Rc::new(Closure {
                        params: &b.params,
                        body: &b.body,
                        scope: scope.clone(),
                        line: b.line,
                    })));
                }
                let has_block = call_args.block.is_some();
                let r = match recv {
                    Some(Value::SelfObj) | None => self.call_fn(name, call_args, line, scope),
                    Some(r) => self.call_method(r, name, call_args, line),
                };
                match r {
                    Err(Flow::Break(v)) if has_block => Ok(v),
                    other => other,
                }
            }
            Kind::Splat(_) | Kind::DoubleSplat(_) | Kind::BlockPass(_) => Err(invalid(
                line,
                "`*`, `**` and `&` may only appear in argument lists",
            )),
            Kind::Assign { name, value } => {
                let v = self.eval(value, scope)?;
                Scope::set(scope, name, v.clone());
                Ok(v)
            }
            Kind::MultiAssign {
                targets,
                splat,
                value,
            } => {
                let v = self.eval(value, scope)?;
                let items = match &v {
                    Value::Array(items) => items.borrow().clone(),
                    other => vec![other.clone()],
                };
                let after = splat.map_or(0, |at| targets.len() - at - 1);
                for (i, name) in targets.iter().enumerate() {
                    let item = match *splat {
                        Some(at) if i == at => Value::array(
                            items
                                .get(at..items.len().saturating_sub(after).max(at))
                                .unwrap_or_default()
                                .to_vec(),
                        ),
                        Some(at) if i > at => items
                            .len()
                            .checked_sub(targets.len() - i)
                            .and_then(|j| items.get(j.max(at)))
                            .cloned()
                            .unwrap_or(Value::Nil),
                        _ => items.get(i).cloned().unwrap_or(Value::Nil),
                    };
                    Scope::set(scope, name, item);
                }
                Ok(v)
            }
            Kind::IVarAssign { name, value } => {
                let v = self.eval(value, scope)?;
                self.ivars.insert(name.clone(), v.clone());
                Ok(v)
            }
            Kind::ConstAssign { name, value } => {
                let v = self.eval(value, scope)?;
                self.consts.insert(name.clone(), v.clone());
                Ok(v)
            }
            Kind::IndexAssign { recv, args, value } => {
                let r = self.eval(recv, scope)?;
                let mut a = self.eval_args(args, scope)?.all();
                let v = self.eval(value, scope)?;
                a.push(v.clone());
                self.call_method(
                    r,
                    "[]=",
                    Args {
                        pos: a,
                        ..Args::default()
                    },
                    line,
                )?;
                Ok(v)
            }
            Kind::AttrAssign { recv, name, value } => {
                let r = self.eval(recv, scope)?;
                let v = self.eval(value, scope)?;
                self.call_method(
                    r,
                    &format!("{name}="),
                    Args {
                        pos: vec![v.clone()],
                        ..Args::default()
                    },
                    line,
                )?;
                Ok(v)
            }
            Kind::OpAssign { target, op, value } => self.op_assign(target, op, value, scope, line),
            Kind::And(a, b) => {
                let l = self.eval(a, scope)?;
                if l.truthy() {
                    self.eval(b, scope)
                } else {
                    Ok(l)
                }
            }
            Kind::Or(a, b) => {
                let l = self.eval(a, scope)?;
                if l.truthy() {
                    Ok(l)
                } else {
                    self.eval(b, scope)
                }
            }
            Kind::Not(a) => Ok(Value::Bool(!self.eval(a, scope)?.truthy())),
            Kind::If { cond, then, els } => {
                if self.eval(cond, scope)?.truthy() {
                    self.eval_body(then, scope)
                } else {
                    self.eval_body(els, scope)
                }
            }
            Kind::Case {
                subject,
                whens,
                els,
            } => {
                let subject = match subject {
                    Some(s) => Some(self.eval(s, scope)?),
                    None => None,
                };
                for (values, body) in whens {
                    for v in values {
                        let candidates = match &v.kind {
                            Kind::Splat(inner) => match self.eval(inner, scope)? {
                                Value::Array(items) => items.borrow().clone(),
                                other => vec![other],
                            },
                            _ => vec![self.eval(v, scope)?],
                        };
                        for c in candidates {
                            let hit = match &subject {
                                None => c.truthy(),
                                Some(s) => self.case_eq(&c, s),
                            };
                            if hit {
                                return self.eval_body(body, scope);
                            }
                        }
                    }
                }
                self.eval_body(els, scope)
            }
            Kind::While { cond, body, until } => {
                let mut guard = 0u32;
                loop {
                    if self.eval(cond, scope)?.truthy() == *until {
                        break;
                    }
                    guard += 1;
                    if guard > 1_000_000 {
                        return Err(invalid(
                            line,
                            "loop ran more than 1,000,000 times; stopping",
                        ));
                    }
                    match self.eval_body(body, scope) {
                        Ok(_) | Err(Flow::Next(_)) => {}
                        Err(Flow::Break(v)) => return Ok(v),
                        Err(e) => return Err(e),
                    }
                }
                Ok(Value::Nil)
            }
            Kind::Module { name, body } => {
                self.classes.entry(name.clone()).or_insert(ClassDef {
                    superclass: None,
                    body,
                    file: self.file.clone(),
                });
                // A module inside `class << self` keeps making functions.
                let target = match self.def_target {
                    DefTarget::FormulaClass | DefTarget::ModuleFunctions(_) => {
                        DefTarget::ModuleFunctions(name.clone())
                    }
                    DefTarget::Formula | DefTarget::Module(_) => DefTarget::Module(name.clone()),
                };
                let saved = std::mem::replace(&mut self.def_target, target);
                let r = self.eval_body(body, &Scope::root());
                self.def_target = saved;
                r.map(|_| Value::Nil)
            }
            Kind::Def { name, params, body } => {
                let (plain, singleton) = match name.strip_prefix("self.") {
                    Some(plain) => (plain, true),
                    None => (name.as_str(), false),
                };
                let def = Method::Def(params, body);
                match &self.def_target {
                    DefTarget::Module(module) if !singleton => self
                        .module_methods
                        .entry(module.clone())
                        .or_default()
                        .push((plain.to_owned(), def)),
                    DefTarget::Module(module) | DefTarget::ModuleFunctions(module) => {
                        self.module_functions
                            .entry(module.clone())
                            .or_default()
                            .insert(plain.to_owned(), def);
                    }
                    DefTarget::Formula | DefTarget::FormulaClass => {
                        let table =
                            if singleton || matches!(self.def_target, DefTarget::FormulaClass) {
                                &mut self.smethods
                            } else {
                                &mut self.methods
                            };
                        if let Some(old) = table.insert(plain.to_owned(), def) {
                            self.supers.entry(plain.to_owned()).or_default().push(old);
                        }
                    }
                }
                Ok(Value::sym(plain))
            }
            Kind::SClass(body) => {
                let target = match &self.def_target {
                    DefTarget::Formula | DefTarget::FormulaClass => DefTarget::FormulaClass,
                    DefTarget::Module(module) | DefTarget::ModuleFunctions(module) => {
                        DefTarget::ModuleFunctions(module.clone())
                    }
                };
                let saved = std::mem::replace(&mut self.def_target, target);
                let r = self.eval_body(body, &Scope::root());
                self.def_target = saved;
                r.map(|_| Value::Nil)
            }
            Kind::Range { lo, hi, exclusive } => {
                let lo = match lo {
                    Some(n) => self.eval(n, scope)?,
                    None => Value::Nil,
                };
                let hi = match hi {
                    Some(n) => self.eval(n, scope)?,
                    None => Value::Nil,
                };
                Ok(Value::Range(Rc::new((lo, hi, *exclusive))))
            }
            Kind::Magic(which) => {
                if self.file.as_os_str().is_empty() {
                    return Err(unsupported(
                        line,
                        &format!("`{which}` in a formula read without its file"),
                        "",
                    ));
                }
                Ok(Value::str(match *which {
                    "__dir__" => self
                        .file
                        .parent()
                        .unwrap_or(&self.file)
                        .to_string_lossy()
                        .into_owned(),
                    _ => self.file.to_string_lossy().into_owned(),
                }))
            }
            Kind::Class {
                name,
                superclass,
                body,
            } => self.eval_class(name, superclass.as_deref(), body, line, scope),
            Kind::Return(v) => {
                let v = match v {
                    Some(v) => self.eval(v, scope)?,
                    None => Value::Nil,
                };
                Err(Flow::Return(v))
            }
            Kind::Next(v) => {
                let v = match v {
                    Some(v) => self.eval(v, scope)?,
                    None => Value::Nil,
                };
                Err(Flow::Next(v))
            }
            Kind::Break(v) => {
                let v = match v {
                    Some(v) => self.eval(v, scope)?,
                    None => Value::Nil,
                };
                Err(Flow::Break(v))
            }
            Kind::Seq(body) => self.eval_body(body, scope),
            Kind::Begin {
                body,
                rescues,
                else_body,
                ensure,
            } => {
                let mut r = self.eval_body(body, scope);
                // Errors of the program (raise, failed commands, I/O) are
                // rescued; ferment's own limits (unsupported Ruby) are not.
                if let Err(Flow::Err(error)) = &r
                    && !matches!(
                        error.kind,
                        ErrorKind::Unsupported | ErrorKind::Syntax | ErrorKind::NeedsBuild
                    )
                    && let Some(clause) = rescues.first()
                {
                    let error = error.clone();
                    if let Some(var) = &clause.var {
                        let exception = exception_object(&error.message);
                        Scope::set(scope, var, exception);
                    }
                    r = self.eval_body(&clause.body, scope);
                } else if r.is_ok() && !else_body.is_empty() {
                    r = self.eval_body(else_body, scope);
                }
                if !ensure.is_empty() {
                    self.eval_body(ensure, scope)?;
                }
                r
            }
            Kind::Defined(expr) => Ok(match &expr.kind {
                Kind::Var(_) => Value::str("local-variable"),
                Kind::IVar(name) if self.ivars.contains_key(name) => {
                    Value::str("instance-variable")
                }
                Kind::IVar(_) => Value::Nil,
                Kind::Const { .. } => match self.eval(expr, scope) {
                    Ok(_) => Value::str("constant"),
                    Err(_) => Value::Nil,
                },
                Kind::Call {
                    recv: None, name, ..
                } => {
                    if self.methods.contains_key(name) || self.smethods.contains_key(name) {
                        Value::str("method")
                    } else {
                        Value::Nil
                    }
                }
                Kind::Call {
                    recv: Some(recv), ..
                } => match self.eval(recv, scope) {
                    Ok(Value::Nil) | Err(_) => Value::Nil,
                    Ok(_) => Value::str("method"),
                },
                _ => Value::str("expression"),
            }),
            Kind::Unsupported(what) => Err(unsupported(line, what, "")),
        }
    }

    fn interpolate(
        &mut self,
        parts: &'a [Node],
        scope: &Shared<Scope<'a>>,
    ) -> Result<String, Flow<'a>> {
        let mut out = String::new();
        for p in parts {
            match &p.kind {
                Kind::Str(s) => out.push_str(s),
                _ => out.push_str(&self.eval(p, scope)?.to_s()),
            }
        }
        Ok(out)
    }

    fn eval_hash(&mut self, pairs: &'a [(Node, Node)], scope: &Shared<Scope<'a>>) -> R<'a> {
        let mut out: Vec<(Value<'a>, Value<'a>)> = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            if let Kind::DoubleSplat(inner) = &k.kind {
                if let Value::Hash(h) = self.eval(inner, scope)? {
                    for (k, v) in h.borrow().iter() {
                        hash_insert(&mut out, k.clone(), v.clone());
                    }
                }
                continue;
            }
            let k = self.eval(k, scope)?;
            let v = self.eval(v, scope)?;
            hash_insert(&mut out, k, v);
        }
        Ok(Value::hash(out))
    }

    pub(crate) fn eval_args(
        &mut self,
        args: &'a [Node],
        scope: &Shared<Scope<'a>>,
    ) -> Result<Args<'a>, Flow<'a>> {
        let mut out = Args::default();
        for a in args {
            match &a.kind {
                Kind::Splat(inner) => match self.eval(inner, scope)? {
                    Value::Array(items) => out.pos.extend(items.borrow().iter().cloned()),
                    Value::Nil => {}
                    other => out.pos.push(other),
                },
                Kind::DoubleSplat(inner) => {
                    let v = self.eval(inner, scope)?;
                    out.kw = Some(merge_kw(out.kw.take(), v));
                }
                Kind::BlockPass(inner) => match self.eval(inner, scope)? {
                    Value::Proc(c) => out.block = Some(BlockArg::Closure(c)),
                    Value::Sym(s) => out.block = Some(BlockArg::Sym(s)),
                    Value::Nil => {}
                    other => {
                        return Err(invalid(
                            a.line,
                            format!("`&` needs a block or a symbol, not {}", other.type_name()),
                        ));
                    }
                },
                Kind::Hash {
                    pairs,
                    braces: false,
                } => {
                    let v = self.eval_hash(pairs, scope)?;
                    out.kw = Some(merge_kw(out.kw.take(), v));
                }
                _ => out.pos.push(self.eval(a, scope)?),
            }
        }
        Ok(out)
    }

    fn op_assign(
        &mut self,
        target: &'a Node,
        op: &str,
        value: &'a Node,
        scope: &Shared<Scope<'a>>,
        line: usize,
    ) -> R<'a> {
        // Evaluate the receiver and index once.
        let (current, place): (Value<'a>, Place<'a>) = match &target.kind {
            Kind::Var(name) => (
                Scope::get(scope, name).unwrap_or(Value::Nil),
                Place::Var(name),
            ),
            Kind::IVar(name) => (
                self.ivars.get(name).cloned().unwrap_or(Value::Nil),
                Place::IVar(name),
            ),
            Kind::Const { scope: None, name } => (
                self.consts.get(name).cloned().unwrap_or(Value::Nil),
                Place::Const(name),
            ),
            Kind::Call {
                recv: Some(recv),
                name,
                args,
                ..
            } if name == "[]" => {
                let r = self.eval(recv, scope)?;
                let a = self.eval_args(args, scope)?.all();
                let cur = self.call_method(
                    r.clone(),
                    "[]",
                    Args {
                        pos: a.clone(),
                        ..Args::default()
                    },
                    line,
                )?;
                (cur, Place::Index(r, a))
            }
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`{op}=` on this target"),
                    "local variables, instance variables, constants and `x[i]`",
                ));
            }
        };
        let new = match op {
            "||" => {
                if current.truthy() {
                    return Ok(current);
                }
                self.eval(value, scope)?
            }
            "&&" => {
                if !current.truthy() {
                    return Ok(current);
                }
                self.eval(value, scope)?
            }
            _ => {
                let rhs = self.eval(value, scope)?;
                self.call_method(
                    current,
                    op,
                    Args {
                        pos: vec![rhs],
                        ..Args::default()
                    },
                    line,
                )?
            }
        };
        match place {
            Place::Var(name) => Scope::set(scope, name, new.clone()),
            Place::IVar(name) => {
                self.ivars.insert(name.to_string(), new.clone());
            }
            Place::Const(name) => {
                self.consts.insert(name.to_string(), new.clone());
            }
            Place::Index(r, mut a) => {
                a.push(new.clone());
                self.call_method(
                    r,
                    "[]=",
                    Args {
                        pos: a,
                        ..Args::default()
                    },
                    line,
                )?;
            }
        }
        Ok(new)
    }

    fn case_eq(&mut self, pattern: &Value<'a>, v: &Value<'a>) -> bool {
        match pattern {
            Value::Module(m) => v.type_name() == *m,
            Value::Range(range) => range_covers(range, v),
            Value::Regex(src) if matches!(v, Value::Str(_) | Value::Sym(_)) => {
                let src = src.clone();
                let subject = Value::str(v.to_s());
                let args = Args {
                    pos: vec![subject],
                    ..Args::default()
                };
                self.regexp_method(&src, "===", args, 0)
                    .is_ok_and(|hit| hit.truthy())
            }
            _ => pattern.eq_value(v),
        }
    }

    /// Methods of a Range: membership directly, everything else on the
    /// integers it holds (as an Array).
    fn range_method(
        &mut self,
        range: &Rc<(Value<'a>, Value<'a>, bool)>,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let (lo, hi, exclusive) = (&range.0, &range.1, range.2);
        match name {
            "include?" | "cover?" | "member?" | "===" => {
                let v = args.pos.first().cloned().unwrap_or(Value::Nil);
                return Ok(Value::Bool(range_covers(range, &v)));
            }
            "begin" | "first" if args.pos.is_empty() => return Ok(lo.clone()),
            "end" => return Ok(hi.clone()),
            "exclude_end?" => return Ok(Value::Bool(exclusive)),
            _ => {}
        }
        let (Value::Int(start), Value::Int(end)) = (lo, hi) else {
            return Err(unsupported(
                line,
                &format!("`Range#{name}` on {}", Value::Range(range.clone()).to_s()),
                "include?, cover?, ===, begin, end; other methods on integer ranges with both ends",
            ));
        };
        let end = if exclusive { *end - 1 } else { *end };
        if end
            .checked_sub(*start)
            .is_none_or(|count| count > 1_000_000)
        {
            return Err(invalid(line, "a range of more than a million integers"));
        }
        let items: Vec<Value<'a>> = (*start..=end).map(Value::Int).collect();
        let name = if name == "entries" { "to_a" } else { name };
        self.call_method(Value::array(items), name, args, line)
    }

    /// `super` inside a method: the definition the current one replaced,
    /// with the same arguments when `super` passes none.
    fn call_super(&mut self, args: Args<'a>, line: usize) -> R<'a> {
        let Some((name, level, current)) = self.super_stack.last().cloned() else {
            return Err(invalid(line, "`super` outside a method"));
        };
        let chain = self.supers.get(&name).cloned().unwrap_or_default();
        let Some(m) = chain
            .len()
            .checked_sub(level + 1)
            .and_then(|i| chain.get(i).cloned())
        else {
            // The method replaced a built-in one (`initialize`, `caveats`, ...).
            return Ok(Value::Nil);
        };
        let args = if args.pos.is_empty() && args.kw.is_none() && args.block.is_none() {
            Args {
                pos: current,
                ..Args::default()
            }
        } else {
            args
        };
        self.pending_super_level = Some(level + 1);
        self.call_user(&name, m, args, line)
    }

    /// `class` and its known superclasses, nearest first.
    pub(crate) fn class_chain(&self, class: &str) -> Vec<String> {
        let mut chain = vec![class.to_owned()];
        while let Some(parent) = chain
            .last()
            .and_then(|c| self.classes.get(c))
            .and_then(|c| c.superclass.clone())
        {
            if chain.contains(&parent) || chain.len() > 32 {
                break;
            }
            chain.push(parent);
        }
        chain
    }

    /// The instance method `name` of `class` or its superclasses.
    fn find_instance_method(&self, class: &str, name: &str) -> Option<Method<'a>> {
        self.class_chain(class).iter().find_map(|c| {
            self.module_methods.get(c).and_then(|methods| {
                methods
                    .iter()
                    .rev()
                    .find(|(n, _)| n == name)
                    .map(|(_, m)| m.clone())
            })
        })
    }

    /// `Class.new(...)`: a new object, with the class's `initialize` run.
    fn instantiate(&mut self, class: String, args: Args<'a>, line: usize) -> R<'a> {
        if let Some(reason) = self.class_errors.get(&class) {
            return Err(unsupported(
                line,
                &format!("`{class}.new` (its class body failed: {reason})"),
                "",
            ));
        }
        let obj = Rc::new(Object {
            class: class.clone(),
            ivars: Default::default(),
        });
        if let Some(init) = self.find_instance_method(&class, "initialize") {
            self.call_on_object(&obj, "initialize", init, args, line)?;
        }
        Ok(Value::Object(obj))
    }

    /// Methods of an object of a tap class.
    fn object_call(
        &mut self,
        obj: &Rc<Object<'a>>,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        if obj.class == "RuntimeError" && matches!(name, "message" | "to_s" | "full_message") {
            return Ok(obj
                .ivars
                .borrow()
                .get("@message")
                .cloned()
                .unwrap_or(Value::Nil));
        }
        if obj.class == "SystemCommand::Result" {
            let ivar = |key: &str| obj.ivars.borrow().get(key).cloned().unwrap_or(Value::Nil);
            let ok = ivar("@success").truthy();
            return Ok(match name {
                "stdout" | "merged_output" | "to_s" => ivar("@stdout"),
                "stderr" => Value::str(""),
                "success?" => Value::Bool(ok),
                "exit_status" | "status" => Value::Int(if ok { 0 } else { 1 }),
                _ => {
                    return Err(invalid(
                        line,
                        format!(
                            "undefined method `{name}` for a system_command result; use stdout, success?, exit_status"
                        ),
                    ));
                }
            });
        }
        if let Some(m) = self.find_instance_method(&obj.class, name) {
            return self.call_on_object(obj, name, m, args, line);
        }
        Ok(match name {
            "class" => Value::Class(obj.class.as_str().into()),
            "is_a?" | "kind_of?" | "instance_of?" => Value::Bool(matches!(
                args.pos.first(),
                Some(Value::Class(c)) if self.class_chain(&obj.class).iter().any(|k| **k == **c)
            )),
            "respond_to?" => {
                let method = args.pos.first().map(Value::to_s).unwrap_or_default();
                Value::Bool(self.find_instance_method(&obj.class, &method).is_some())
            }
            "instance_variable_get" => {
                let ivar = args.pos.first().map(Value::to_s).unwrap_or_default();
                obj.ivars.borrow().get(&ivar).cloned().unwrap_or(Value::Nil)
            }
            "nil?" => Value::Bool(false),
            "to_s" | "inspect" => Value::str(format!("#<{}>", obj.class)),
            _ => {
                return Err(invalid(
                    line,
                    format!("undefined method `{name}` for an instance of {}", obj.class),
                ));
            }
        })
    }

    /// Run a method with `obj` as `self`: its instance variables, its class's
    /// methods for implicit calls. Globals (`$x`) stay shared.
    fn call_on_object(
        &mut self,
        obj: &Rc<Object<'a>>,
        name: &str,
        m: Method<'a>,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let mut table = obj.ivars.borrow().clone();
        for (key, value) in self.ivars.iter().filter(|(k, _)| k.starts_with('$')) {
            table.insert(key.clone(), value.clone());
        }
        let saved_ivars = std::mem::replace(&mut self.ivars, table);
        let r = self.call_as(Receiver::Object(obj.clone()), name, m, args, line);
        let table = std::mem::replace(&mut self.ivars, saved_ivars);
        for (key, value) in table {
            if key.starts_with('$') {
                self.ivars.insert(key, value);
            } else {
                obj.ivars.borrow_mut().insert(key, value);
            }
        }
        r
    }

    /// Run a user method with `receiver` as `self`; the previous receiver
    /// comes back on every path, errors included.
    fn call_as(
        &mut self,
        receiver: Receiver<'a>,
        name: &str,
        m: Method<'a>,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let saved = std::mem::replace(&mut self.receiver, receiver);
        let r = self.call_user(name, m, args, line);
        self.receiver = saved;
        r
    }

    /// The module function `name` of `class` or its superclasses.
    fn find_module_function(&self, class: &str, name: &str) -> Option<Method<'a>> {
        self.class_chain(class).iter().find_map(|c| {
            self.module_functions
                .get(c)
                .and_then(|f| f.get(name))
                .cloned()
        })
    }

    /// Whether `class` is Formula or descends from it through known classes.
    fn descends_from_formula(&self, class: &str) -> bool {
        self.class_chain(class).iter().any(|c| c == "Formula")
    }

    fn eval_class(
        &mut self,
        name: &str,
        superclass: Option<&'a Node>,
        body: &'a [Node],
        _line: usize,
        _scope: &Shared<Scope<'a>>,
    ) -> R<'a> {
        let superclass = superclass.and_then(|s| match &s.kind {
            Kind::Const { scope: None, name } => Some(name.clone()),
            Kind::Const {
                scope: Some(_),
                name,
            } => Some(name.clone()),
            _ => None,
        });
        let short = name.rsplit("::").next().unwrap_or(name).to_owned();
        self.classes.insert(
            short.clone(),
            ClassDef {
                superclass: superclass.clone(),
                body,
                file: self.file.clone(),
            },
        );
        let formula_class = superclass
            .as_deref()
            .is_some_and(|s| self.descends_from_formula(s));
        if formula_class && !matches!(self.dsl, Dsl::Formula(_)) {
            return Ok(Value::Nil);
        }
        if !formula_class {
            // A helper class (config readers, requirements, strategies): its
            // methods are kept for its instances. A body ferment cannot run
            // only matters if the class is used.
            let saved = std::mem::replace(&mut self.def_target, DefTarget::Module(short.clone()));
            let r = self.eval_body(body, &Scope::root());
            self.def_target = saved;
            if let Err(flow) = r {
                self.class_errors
                    .insert(short, flow.into_error(_line).message);
            }
            return Ok(Value::Nil);
        }
        let is_formula = match &self.formula_class {
            Some(expected) => *expected == short,
            None => self.loaded.is_empty() || self.file == self.main_file(),
        };
        if !is_formula {
            return Ok(Value::Nil);
        }
        if let Dsl::Formula(st) = &mut self.dsl {
            st.class_name = Some(short.clone());
        }
        // Ancestor bodies first (root to leaf), then this class's own.
        let mut chain = vec![short.clone()];
        let mut current = superclass;
        while let Some(parent) = current.filter(|p| p != "Formula") {
            if chain.contains(&parent) {
                break;
            }
            current = self.classes.get(&parent).and_then(|c| c.superclass.clone());
            chain.push(parent);
        }
        for class in chain.iter().rev() {
            let Some(def) = self.classes.get(class).cloned() else {
                continue;
            };
            let saved_file = std::mem::replace(&mut self.file, def.file);
            self.ancestor_body = *class != short;
            let r = self.eval_body(def.body, &Scope::root());
            self.ancestor_body = false;
            self.file = saved_file;
            r?;
        }
        // brew instantiates the class: a tap's `initialize(name, path, spec, ...)` runs.
        if let Some(init) = self.methods.get("initialize").cloned() {
            let args = Args {
                pos: vec![
                    Value::str(&self.name),
                    Value::str(self.file.to_string_lossy()),
                    Value::sym("stable"),
                ],
                ..Args::default()
            };
            self.call_user("initialize", init, args, _line)?;
        }
        Ok(Value::Nil)
    }

    /// The formula's own file (the first file evaluated).
    fn main_file(&self) -> PathBuf {
        self.files
            .first()
            .map(|(p, _)| p.clone())
            .unwrap_or_default()
    }

    /// `require` / `require_relative` of a file of the tap: evaluate it once.
    /// Library requires (`"formula"`, `"json"`, ...) do nothing.
    fn require_file(&mut self, name: &str, target: &str, line: usize) -> R<'a> {
        let base = self
            .file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let raw = if name == "require_relative"
            || target.starts_with("./")
            || target.starts_with("../")
        {
            base.join(target)
        } else {
            PathBuf::from(target)
        };
        let mut path = normalize(&raw);
        if path.extension().is_none() {
            path.set_extension("rb");
        }
        let found = self
            .files
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(p, body)| (p.clone(), *body));
        match found {
            Some((file, body)) => {
                if self.loaded.contains(&file) {
                    return Ok(Value::Bool(false));
                }
                self.loaded.push(file.clone());
                let saved_file = std::mem::replace(&mut self.file, file);
                let r = self.eval_body(body, &Scope::root());
                self.file = saved_file;
                r.map(|_| Value::Bool(true))
            }
            None if name == "require_relative" || raw.is_absolute() => Err(unsupported(
                line,
                &format!(
                    "`{name}` of {} (not a file of this tap, or not found when the formula was read)",
                    path.display()
                ),
                "requiring the tap's own files by a literal path",
            )),
            None => Ok(Value::Bool(true)),
        }
    }

    // ----- calls -----

    /// Call a block with arguments, using Ruby's block parameter rules.
    pub(crate) fn yield_block(
        &mut self,
        blk: &BlockArg<'a>,
        args: Vec<Value<'a>>,
        line: usize,
    ) -> R<'a> {
        match blk {
            BlockArg::Sym(name) => {
                let mut args = args.into_iter();
                let recv = args.next().unwrap_or(Value::Nil);
                self.call_method(
                    recv,
                    name,
                    Args {
                        pos: args.collect(),
                        ..Args::default()
                    },
                    line,
                )
            }
            BlockArg::Closure(c) => {
                // A proc can call itself, so blocks count toward the same
                // depth limit as methods.
                self.depth += 1;
                if self.depth > 200 {
                    self.depth -= 1;
                    return Err(invalid(line, "a block recursed more than 200 levels deep"));
                }
                let scope = Scope::child(&c.scope);
                let r = self
                    .bind_block_params(c.params, args, &scope)
                    .and_then(|()| self.eval_body(c.body, &scope));
                self.depth -= 1;
                match r {
                    Err(Flow::Next(v)) => Ok(v),
                    other => other,
                }
            }
        }
    }

    fn bind_block_params(
        &mut self,
        params: &'a [Param],
        mut args: Vec<Value<'a>>,
        scope: &Shared<Scope<'a>>,
    ) -> Result<(), Flow<'a>> {
        let positional = params
            .iter()
            .filter(|p| {
                matches!(
                    p,
                    Param::Req(_) | Param::Opt(..) | Param::Destructure(_) | Param::Rest(_)
                )
            })
            .count();
        if positional > 1
            && args.len() == 1
            && let Value::Array(items) = &args[0]
        {
            let items = items.borrow().clone();
            args = items;
        }
        let mut it = args.into_iter();
        for p in params {
            match p {
                Param::Req(name) => Scope::define(scope, name, it.next().unwrap_or(Value::Nil)),
                Param::Opt(name, default) => {
                    let v = match it.next() {
                        Some(v) => v,
                        None => self.eval(default, scope)?,
                    };
                    Scope::define(scope, name, v);
                }
                Param::Rest(name) => {
                    Scope::define(scope, name, Value::array(it.by_ref().collect()))
                }
                Param::Destructure(names) => {
                    let items = match it.next() {
                        Some(Value::Array(a)) => a.borrow().clone(),
                        Some(other) => vec![other],
                        None => Vec::new(),
                    };
                    for (i, n) in names.iter().enumerate() {
                        Scope::define(scope, n, items.get(i).cloned().unwrap_or(Value::Nil));
                    }
                }
                Param::Key(name, _) | Param::KeyRest(name) | Param::Block(name) => {
                    Scope::define(scope, name, Value::Nil)
                }
            }
        }
        Ok(())
    }

    pub(crate) fn call_user(
        &mut self,
        name: &str,
        m: Method<'a>,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        // Taken first, so a failed depth check cannot leave it for the next call.
        let level = self.pending_super_level.take().unwrap_or(0);
        self.depth += 1;
        if self.depth > 200 {
            self.depth -= 1;
            return Err(invalid(
                line,
                format!("`{name}` recursed more than 200 levels deep"),
            ));
        }
        let r = match m {
            Method::Proc(c) => self.yield_block(&BlockArg::Closure(c), args.all(), line),
            Method::Def(params, body) => {
                let scope = Scope::root();
                self.super_stack
                    .push((name.to_owned(), level, args.pos.clone()));
                let r = match self.bind_method_params(name, params, args, &scope, line) {
                    Ok(()) => self.eval_body(body, &scope),
                    Err(e) => Err(e),
                };
                self.super_stack.pop();
                r
            }
            Method::Reader(ivar) => Ok(self.ivars.get(&*ivar).cloned().unwrap_or(Value::Nil)),
            Method::Writer(ivar) => {
                let value = args.pos.into_iter().next().unwrap_or(Value::Nil);
                self.ivars.insert(ivar.to_string(), value.clone());
                Ok(value)
            }
        };
        self.depth -= 1;
        match r {
            Err(Flow::Return(v)) => Ok(v),
            Err(Flow::Next(v)) => Ok(v),
            other => other,
        }
    }

    fn bind_method_params(
        &mut self,
        name: &str,
        params: &'a [Param],
        args: Args<'a>,
        scope: &Shared<Scope<'a>>,
        line: usize,
    ) -> Result<(), Flow<'a>> {
        let takes_kw = params
            .iter()
            .any(|p| matches!(p, Param::Key(..) | Param::KeyRest(_)));
        let pos = if takes_kw {
            args.pos.clone()
        } else {
            args.all()
        };
        let required = params.iter().filter(|p| matches!(p, Param::Req(_))).count();
        let optional = params
            .iter()
            .filter(|p| matches!(p, Param::Opt(..)))
            .count();
        let rest = params.iter().any(|p| matches!(p, Param::Rest(_)));
        if pos.len() < required || (!rest && pos.len() > required + optional) {
            return Err(invalid(
                line,
                format!(
                    "`{name}` takes {required}{} arguments, but the call passed {}",
                    if rest { "+" } else { "" },
                    pos.len()
                ),
            ));
        }
        let mut extra_opt = pos.len() - required;
        let mut it = pos.into_iter();
        for p in params {
            match p {
                Param::Req(n) => Scope::define(scope, n, it.next().unwrap_or(Value::Nil)),
                Param::Opt(n, default) => {
                    let v = if extra_opt > 0 {
                        extra_opt -= 1;
                        it.next().unwrap_or(Value::Nil)
                    } else {
                        self.eval(default, scope)?
                    };
                    Scope::define(scope, n, v);
                }
                Param::Rest(n) => Scope::define(scope, n, Value::array(it.by_ref().collect())),
                Param::Key(n, default) => {
                    let v = match args.kw(n) {
                        Some(v) => v,
                        None => match default {
                            Some(d) => self.eval(d, scope)?,
                            None => {
                                return Err(invalid(
                                    line,
                                    format!("`{name}` needs the keyword argument `{n}:`"),
                                ));
                            }
                        },
                    };
                    Scope::define(scope, n, v);
                }
                Param::KeyRest(n) => Scope::define(
                    scope,
                    n,
                    args.kw.clone().unwrap_or_else(|| Value::hash(Vec::new())),
                ),
                Param::Block(n) => {
                    let v = match &args.block {
                        Some(BlockArg::Closure(c)) => Value::Proc(c.clone()),
                        _ => Value::Nil,
                    };
                    Scope::define(scope, n, v);
                }
                Param::Destructure(_) => {
                    return Err(unsupported(line, "destructuring method parameters", ""));
                }
            }
        }
        Ok(())
    }

    /// A call without an explicit receiver: user methods, then the active
    /// DSL, then Kernel functions.
    pub(crate) fn call_fn(
        &mut self,
        name: &str,
        mut args: Args<'a>,
        line: usize,
        scope: &Shared<Scope<'a>>,
    ) -> R<'a> {
        if matches!(self.collector, Collector::Steps(_)) {
            return self.steps_fn(name, args, line);
        }
        if name == "super" {
            return self.call_super(args, line);
        }
        if matches!(name, "attr_reader" | "attr_writer" | "attr_accessor") {
            for attr in &args.pos {
                let attr = attr.to_s();
                let ivar: Rc<str> = format!("@{attr}").into();
                let mut defs = Vec::new();
                if name != "attr_writer" {
                    defs.push((attr.clone(), Method::Reader(ivar.clone())));
                }
                if name != "attr_reader" {
                    defs.push((format!("{attr}="), Method::Writer(ivar)));
                }
                for (method, def) in defs {
                    match &self.def_target {
                        DefTarget::Module(module) => {
                            self.module_methods
                                .entry(module.clone())
                                .or_default()
                                .push((method, def));
                        }
                        DefTarget::ModuleFunctions(module) => {
                            self.module_functions
                                .entry(module.clone())
                                .or_default()
                                .insert(method, def);
                        }
                        DefTarget::FormulaClass => {
                            self.smethods.insert(method, def);
                        }
                        DefTarget::Formula => {
                            self.methods.insert(method, def);
                        }
                    }
                }
            }
            return Ok(Value::Nil);
        }
        // A method of the object or module that is `self`.
        match self.receiver.clone() {
            Receiver::Object(obj) => {
                if let Some(m) = self.find_instance_method(&obj.class, name) {
                    return self.call_on_object(&obj, name, m, args, line);
                }
            }
            Receiver::Module(module) => {
                if let Some(m) = self.find_module_function(&module, name) {
                    return self.call_as(Receiver::Module(module), name, m, args, line);
                }
            }
            Receiver::Formula | Receiver::FormulaClass => {}
        }
        // `include`/`extend` of a module of the tap; `prepend` only patches
        // brew's own classes, which ferment does not run.
        if matches!(name, "include" | "extend" | "prepend")
            && let Some(Value::Class(module)) = args.pos.first()
        {
            let module = module.to_string();
            if name != "prepend" {
                let methods = self
                    .module_methods
                    .get(&module)
                    .cloned()
                    .unwrap_or_default();
                if let DefTarget::Module(current) | DefTarget::ModuleFunctions(current) =
                    &self.def_target
                    && name == "include"
                {
                    self.module_methods
                        .entry(current.clone())
                        .or_default()
                        .extend(methods);
                    return Ok(Value::Nil);
                }
                let to_class = name == "extend"
                    || matches!(
                        self.def_target,
                        DefTarget::FormulaClass | DefTarget::ModuleFunctions(_)
                    );
                for (method, body) in methods {
                    let table = if to_class {
                        &mut self.smethods
                    } else {
                        &mut self.methods
                    };
                    table.entry(method).or_insert(body);
                }
            }
            return Ok(Value::Nil);
        }
        // `self.class`: the formula and its class share one method table.
        if name == "class" && args.pos.is_empty() {
            return Ok(Value::SelfObj);
        }
        let class_first = matches!(self.receiver, Receiver::FormulaClass | Receiver::Module(_));
        let (first, second) = if class_first {
            (&self.smethods, &self.methods)
        } else {
            (&self.methods, &self.smethods)
        };
        let found = match first.get(name) {
            Some(m) => Some((m.clone(), class_first)),
            None => second.get(name).map(|m| (m.clone(), !class_first)),
        };
        if let Some((m, class_method)) = found {
            let receiver = match &self.receiver {
                // A helper an object's method calls without a receiver: the
                // object's instance variables are in place, so it stays `self`.
                Receiver::Object(obj) => Receiver::Object(obj.clone()),
                _ if class_method => Receiver::FormulaClass,
                _ => Receiver::Formula,
            };
            return self.call_as(receiver, name, m, args, line);
        }
        if let Some(yes) = self.on_condition(name, &args, line)? {
            if yes && let Some(blk) = args.block.take() {
                self.yield_block(&blk, Vec::new(), line)?;
            }
            return Ok(Value::Nil);
        }
        // brew's stanzas in a base class body set the base class's own
        // attributes; the formula class does not inherit them.
        if self.ancestor_body && matches!(self.dsl, Dsl::Formula(_)) {
            return Ok(Value::Nil);
        }
        let dsl_result = match self.dsl {
            Dsl::Formula(_) => self.formula_fn(name, &mut args, line, scope),
            Dsl::Cask(_) => self.cask_fn(name, &mut args, line),
            Dsl::Brewfile(_) => self.brewfile_fn(name, &mut args, line),
        };
        if let Some(r) = dsl_result {
            return r;
        }
        self.kernel_fn(name, args, line)
    }

    fn kernel_fn(&mut self, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let first_text = || -> Result<String, Flow<'a>> {
            match args.pos.first() {
                Some(v) => Ok(v.to_s()),
                None => Err(invalid(line, format!("`{name}` needs a message argument"))),
            }
        };
        match name {
            "require" | "require_relative"
                if args
                    .pos
                    .first()
                    .is_some_and(|v| matches!(v, Value::Str(_) | Value::Path(_))) =>
            {
                let target = args.pos[0].to_s();
                self.require_file(name, &target, line)
            }
            "puts" | "print" | "p" | "pp" => {
                for v in &args.pos {
                    eprintln!(
                        "{}",
                        if name == "p" || name == "pp" {
                            v.inspect()
                        } else {
                            v.to_s()
                        }
                    );
                }
                Ok(Value::Nil)
            }
            "ohai" | "oh1" => {
                eprintln!(
                    "==> {}",
                    args.pos
                        .iter()
                        .map(Value::to_s)
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                Ok(Value::Nil)
            }
            "opoo" => {
                eprintln!("Warning: {}", first_text()?);
                Ok(Value::Nil)
            }
            "onoe" => {
                eprintln!("Error: {}", first_text()?);
                Ok(Value::Nil)
            }
            "odebug" | "odeprecated" | "odisabled" => Ok(Value::Nil),
            "odie" | "abort" => Err(fail(ErrorKind::Abort, line, first_text()?)),
            "raise" | "fail" => {
                let msg = match args.pos.as_slice() {
                    [] => "unhandled exception".to_string(),
                    [Value::Module(class), msg, ..] => format!("{class}: {}", msg.to_s()),
                    [v, ..] => v.to_s(),
                };
                Err(fail(ErrorKind::Abort, line, msg))
            }
            "Pathname" => Ok(Value::path(first_text()?)),
            "Array" => Ok(match args.pos.into_iter().next() {
                Some(Value::Array(a)) => Value::Array(a),
                Some(Value::Nil) | None => Value::array(Vec::new()),
                Some(Value::Hash(h)) => Value::array(
                    h.borrow()
                        .iter()
                        .map(|(k, v)| Value::array(vec![k.clone(), v.clone()]))
                        .collect(),
                ),
                Some(v) => Value::array(vec![v]),
            }),
            "String" => Ok(Value::str(
                args.pos.first().map(Value::to_s).unwrap_or_default(),
            )),
            "Integer" => match args.pos.first() {
                Some(Value::Int(i)) => Ok(Value::Int(*i)),
                Some(v) => v.to_s().trim().parse().map(Value::Int).map_err(|_| {
                    invalid(line, format!("`Integer({})` is not a number", v.inspect()))
                }),
                None => Err(invalid(line, "`Integer` needs an argument")),
            },
            "format" | "sprintf" => {
                let fmt = first_text()?;
                Ok(Value::str(format_string(&fmt, &args.pos[1..], line)?))
            }
            "block_given?" => Ok(Value::Bool(false)),
            // `include Language::Python::Virtualenv` in a class body.
            "include" | "extend" if args.pos.iter().all(|v| matches!(v, Value::Module(_))) => {
                Ok(Value::Nil)
            }
            // `on_arch_conditional arm: "a", intel: "b"` and the OS form.
            "on_arch_conditional" => Ok(args
                .kw(if self.is_arm() { "arm" } else { "intel" })
                .unwrap_or(Value::Nil)),
            "on_system_conditional" => Ok(args
                .kw(if self.is_mac() { "macos" } else { "linux" })
                .unwrap_or(Value::Nil)),
            // Formula build options; no options are ever passed.
            "build" if args.pos.is_empty() => Ok(Value::Module("BuildOptions")),
            "binding" | "eval" | "instance_eval" | "class_eval" | "send" | "public_send"
            | "lambda" | "proc" | "loop" | "exit" | "exit!" | "sleep" | "fork" | "exec"
            | "spawn" | "at_exit" | "catch" | "throw" | "rand" | "gets" | "open" | "load" => {
                Err(unsupported(line, &format!("`{name}`"), ""))
            }
            _ => Err(unsupported(
                line,
                &format!("the method `{name}`"),
                "the stanzas and helpers listed in ferment's ExecPlan fm-0004, plus methods defined in this file",
            )),
        }
    }

    pub(crate) fn constant(&mut self, parent: Option<Value<'a>>, name: &str, line: usize) -> R<'a> {
        match parent {
            None => {
                if let Some(v) = self.consts.get(name) {
                    return Ok(v.clone());
                }
                if self.classes.contains_key(name) {
                    return Ok(Value::Class(name.into()));
                }
                Ok(match name {
                    "OS" => Value::Module("OS"),
                    "Hardware" => Value::Module("Hardware"),
                    "MacOS" => Value::Module("MacOS"),
                    "Dir" => Value::Module("Dir"),
                    "File" => Value::Module("File"),
                    "FileUtils" => Value::Module("FileUtils"),
                    "Utils" => Value::Module("Utils"),
                    "ENV" => Value::Module("ENV"),
                    "Formula" => Value::Module("Formula"),
                    "Version" => Value::Module("Version"),
                    "Pathname" => Value::Module("Pathname"),
                    "String" => Value::Module("String"),
                    "Array" => Value::Module("Array"),
                    "Hash" => Value::Module("Hash"),
                    "Symbol" => Value::Module("Symbol"),
                    "Integer" => Value::Module("Integer"),
                    "Float" => Value::Module("Float"),
                    "NilClass" => Value::Module("nil"),
                    "RuntimeError" | "StandardError" | "ArgumentError" => {
                        Value::Module("RuntimeError")
                    }
                    // Opaque: `include Language::Python::Virtualenv` is a no-op;
                    // calling its helpers fails (they belong to source builds).
                    "Language" => Value::Module("Language"),
                    // Sorbet: `T.unsafe(x)` and friends are `x`; types are nil.
                    "T" => Value::Module("T"),
                    "JSON" => Value::Module("JSON"),
                    "Regexp" => Value::Module("Regexp"),
                    // Download strategy classes name brew's `using:` symbols.
                    // brew's `info` shows no strategy for the default one.
                    "CurlDownloadStrategy" => Value::Nil,
                    "HomebrewCurlDownloadStrategy" => Value::sym("homebrew_curl"),
                    "NoUnzipCurlDownloadStrategy" => Value::sym("nounzip"),
                    "CurlPostDownloadStrategy" => Value::sym("post"),
                    "GitDownloadStrategy" => Value::sym("git"),
                    "SubversionDownloadStrategy" => Value::sym("svn"),
                    "HOMEBREW_PREFIX" => Value::path(self.prefix.clone()),
                    "HOMEBREW_CELLAR" => Value::path(self.cellar.clone()),
                    _ => {
                        return Err(unsupported(
                            line,
                            &format!("the constant `{name}`"),
                            "OS, Hardware::CPU, MacOS, Dir, File, FileUtils, Utils, ENV, Formula, Version, Pathname, HOMEBREW_PREFIX, HOMEBREW_CELLAR and constants defined in this file",
                        ));
                    }
                })
            }
            Some(Value::Module("Hardware")) if name == "CPU" => Ok(Value::Module("Hardware::CPU")),
            Some(Value::Module("OS")) if name == "Mac" => Ok(Value::Module("MacOS")),
            Some(Value::Module("Regexp")) => match name {
                "IGNORECASE" => Ok(Value::Int(1)),
                "EXTENDED" => Ok(Value::Int(2)),
                "MULTILINE" => Ok(Value::Int(4)),
                _ => Err(unsupported(
                    line,
                    &format!("the constant `Regexp::{name}`"),
                    "IGNORECASE, EXTENDED, MULTILINE",
                )),
            },
            Some(Value::Module("Language")) if name == "Node" => {
                Ok(Value::Module("Language::Node"))
            }
            // `include Language::Node::Shebang` and friends are mixins.
            Some(Value::Module("Language::Node")) => Ok(Value::Module("Language")),
            Some(Value::Module("Language")) => Ok(Value::Module("Language")),
            Some(Value::Module("Utils")) if name == "Shell" => Ok(Value::Module("Utils::Shell")),
            Some(Value::Module(m)) => Err(unsupported(
                line,
                &format!("the constant `{m}::{name}`"),
                "Hardware::CPU, OS::Mac",
            )),
            Some(other) => Err(unsupported(
                line,
                &format!("the constant `{}::{name}`", other.type_name()),
                "",
            )),
        }
    }

    /// Call `name` on a value.
    pub(crate) fn call_method(
        &mut self,
        recv: Value<'a>,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        match &recv {
            Value::Str(_) | Value::Inreplace(_) => self.string_method(recv, name, args, line),
            Value::Array(_) => self.array_method(recv, name, args, line),
            Value::Hash(_) => self.hash_method(recv, name, args, line),
            Value::Int(_) | Value::Float(_) => self.number_method(recv, name, args, line),
            Value::Path(_) => self.path_method(recv, name, args, line),
            Value::Version(_) => self.version_method(recv, name, args, line),
            Value::Module(m) => {
                let m = *m;
                self.module_method(m, name, args, line)
            }
            Value::FormulaRef(n) => {
                let n = n.clone();
                self.formula_ref_method(&n, name, line)
            }
            Value::Resource(n) => {
                let n = n.clone();
                self.resource_method(&n, name, args, line)
            }
            Value::Object(obj) => {
                let obj = obj.clone();
                self.object_call(&obj, name, args, line)
            }
            Value::Range(range) if !matches!(name, "to_s" | "inspect" | "class" | "is_a?") => {
                let range = range.clone();
                self.range_method(&range, name, args, line)
            }
            Value::Class(class)
                if !matches!(name, "to_s" | "name" | "inspect" | "==" | "class") =>
            {
                let class = class.clone();
                if name == "new" {
                    return self.instantiate(class.to_string(), args, line);
                }
                match self.find_module_function(&class, name) {
                    Some(m) => self.call_as(Receiver::Module(class), name, m, args, line),
                    None => Err(unsupported(
                        line,
                        &format!("`{class}.{name}` (a class or module of the tap)"),
                        "module functions defined with `def self.name`",
                    )),
                }
            }
            Value::Venv(venv) => {
                let venv = venv.clone();
                self.venv_method(&venv.0, &venv.1, name, args, line)
            }
            Value::Regex(src)
                if !matches!(
                    name,
                    "inspect" | "class" | "is_a?" | "nil?" | "frozen?" | "freeze" | "dup"
                ) =>
            {
                let src = src.clone();
                self.regexp_method(&src, name, args, line)
            }
            Value::Match(m)
                if !matches!(
                    name,
                    "inspect" | "class" | "is_a?" | "frozen?" | "freeze" | "dup"
                ) =>
            {
                let m = m.clone();
                self.match_method(&m, name, args, line)
            }
            Value::Proc(c) if matches!(name, "call" | "()" | "yield") => {
                let c = c.clone();
                self.yield_block(&BlockArg::Closure(c), args.pos, line)
            }
            // The formula and its class share one method table here.
            Value::SelfObj if name == "class" => Ok(Value::SelfObj),
            Value::SelfObj => {
                let scope = Scope::root();
                self.call_fn(name, args, line, &scope)
            }
            _ => self.object_method(recv, name, args, line, ""),
        }
    }

    /// Methods every value has.
    pub(crate) fn object_method(
        &mut self,
        recv: Value<'a>,
        name: &str,
        args: Args<'a>,
        line: usize,
        supported: &str,
    ) -> R<'a> {
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        Ok(match name {
            "nil?" => Value::Bool(matches!(recv, Value::Nil)),
            "==" | "eql?" | "equal?" | "===" => Value::Bool(recv.eq_value(&arg0)),
            "!=" => Value::Bool(!recv.eq_value(&arg0)),
            "!" => Value::Bool(!recv.truthy()),
            "to_s" => Value::str(recv.to_s()),
            "inspect" => Value::str(recv.inspect()),
            "to_a" if matches!(recv, Value::Nil) => Value::array(Vec::new()),
            "to_h" if matches!(recv, Value::Nil) => Value::hash(Vec::new()),
            "to_i" if matches!(recv, Value::Nil) => Value::Int(0),
            "&" if matches!(recv, Value::Bool(_) | Value::Nil) => {
                Value::Bool(recv.truthy() && arg0.truthy())
            }
            "|" if matches!(recv, Value::Bool(_) | Value::Nil) => {
                Value::Bool(recv.truthy() || arg0.truthy())
            }
            "to_sym" if matches!(recv, Value::Sym(_)) => recv,
            "to_proc" if matches!(recv, Value::Sym(_)) => recv,
            "length" | "size" if matches!(recv, Value::Sym(_)) => {
                Value::Int(recv.to_s().chars().count() as i64)
            }
            "start_with?" | "end_with?" | "upcase" | "downcase" | "<=>" | "empty?"
                if matches!(recv, Value::Sym(_)) =>
            {
                let r = self.string_method(Value::str(recv.to_s()), name, args, line)?;
                match (name, r) {
                    ("upcase" | "downcase", v) => Value::sym(v.to_s()),
                    (_, v) => v,
                }
            }
            "is_a?" | "kind_of?" | "instance_of?" => Value::Bool(match &arg0 {
                Value::Module(m) => recv.type_name() == *m || (*m == "Object"),
                _ => false,
            }),
            "class" => Value::Module(recv.type_name()),
            "frozen?" => Value::Bool(true),
            "freeze" | "itself" => recv,
            "dup" | "clone" => match &recv {
                Value::Array(a) => Value::array(a.borrow().clone()),
                Value::Hash(h) => Value::hash(h.borrow().clone()),
                _ => recv,
            },
            "present?" => Value::Bool(!is_blank(&recv)),
            "blank?" => Value::Bool(is_blank(&recv)),
            "presence" => {
                if is_blank(&recv) {
                    Value::Nil
                } else {
                    recv
                }
            }
            "then" | "yield_self" => match &args.block {
                Some(b) => {
                    let b = b.clone();
                    return self.yield_block(&b, vec![recv], line);
                }
                None => recv,
            },
            "tap" => {
                if let Some(b) = &args.block {
                    let b = b.clone();
                    self.yield_block(&b, vec![recv.clone()], line)?;
                }
                recv
            }
            "respond_to?" => Value::Bool(false),
            _ => {
                let what = format!("`{}.{name}`", recv_desc(&recv));
                return Err(unsupported(line, &what, supported));
            }
        })
    }

    fn string_method(&mut self, recv: Value<'a>, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        if let Some(Value::Regex(src)) = args.pos.first()
            && matches!(
                name,
                "match?"
                    | "=~"
                    | "match"
                    | "start_with?"
                    | "index"
                    | "[]"
                    | "slice"
                    | "scan"
                    | "split"
                    | "sub"
                    | "gsub"
                    | "sub!"
                    | "gsub!"
            )
        {
            let src = src.clone();
            return self.string_regex_method(&recv, &src, name, args, line);
        }
        if matches!(name, "[]" | "slice")
            && let Some(Value::Range(range)) = args.pos.first()
        {
            let chars: Vec<char> = recv.to_s().chars().collect();
            return Ok(match range_bounds(range, chars.len()) {
                Some((start, end)) => Value::str(chars[start..end].iter().collect::<String>()),
                None => Value::Nil,
            });
        }
        let s = recv.to_s();
        let arg = |i: usize| args.pos.get(i).cloned().unwrap_or(Value::Nil);
        let text_arg = |me: &Self, i: usize| -> Result<String, Flow<'a>> {
            match args.pos.get(i) {
                Some(v) => me.text(v, line, &format!("argument {} of `{name}`", i + 1)),
                None => Err(invalid(
                    line,
                    format!("`String#{name}` needs argument {}", i + 1),
                )),
            }
        };
        Ok(match name {
            "to_s" | "to_str" => Value::str(s),
            "to_sym" | "intern" => Value::sym(s),
            "to_i" => Value::Int(leading_int(&s)),
            "to_f" => Value::Float(s.trim().parse().unwrap_or(0.0)),
            "length" | "size" => Value::Int(s.chars().count() as i64),
            "empty?" => Value::Bool(s.is_empty()),
            "include?" => Value::Bool(s.contains(text_arg(self, 0)?.as_str())),
            "start_with?" | "end_with?" => {
                let mut hit = false;
                for v in &args.pos {
                    let p = self.text(v, line, &format!("the argument of `{name}`"))?;
                    hit |= if name == "start_with?" {
                        s.starts_with(&p)
                    } else {
                        s.ends_with(&p)
                    };
                }
                Value::Bool(hit)
            }
            "sub" | "gsub" | "sub!" | "gsub!" => {
                let pat = pattern_text(&arg(0), line)?;
                let rep = match (args.pos.get(1), &args.kw) {
                    (Some(v), _) => self.text(v, line, &format!("the replacement of `{name}`"))?,
                    (None, Some(h)) => {
                        // `gsub(pattern, hash)` written as `gsub "a" => "b"` is not common; reject.
                        return Err(unsupported(
                            line,
                            &format!("`String#{name}` with a hash ({})", h.inspect()),
                            "`sub(pattern, replacement)`",
                        ));
                    }
                    (None, None) => {
                        return Err(unsupported(
                            line,
                            &format!("`String#{name}` with a block"),
                            "`sub(pattern, replacement)`",
                        ));
                    }
                };
                let global = name.starts_with('g');
                let out = if global {
                    s.replace(&pat, &rep)
                } else {
                    s.replacen(&pat, &rep, 1)
                };
                if name.ends_with('!') {
                    let changed = out != s;
                    if let Value::Inreplace(buf) = &recv {
                        if !changed {
                            return Err(fail(
                                ErrorKind::Invalid,
                                line,
                                format!(
                                    "inreplace failed: `{pat}` was not found in the file. The formula does not match the downloaded source"
                                ),
                            ));
                        }
                        *buf.borrow_mut() = out;
                        return Ok(recv.clone());
                    }
                    return Err(unsupported(
                        line,
                        &format!(
                            "`String#{name}` (strings are immutable here; use `{}`)",
                            name.trim_end_matches('!')
                        ),
                        "",
                    ));
                }
                Value::str(out)
            }
            "split" => {
                let limit = match arg(1) {
                    Value::Int(n) if n > 0 => n as usize,
                    _ => usize::MAX,
                };
                let parts: Vec<Value<'a>> = match arg(0) {
                    Value::Nil => s.split_whitespace().map(Value::str).collect(),
                    v => {
                        let sep = pattern_text(&v, line)?;
                        if sep == " " {
                            s.split_whitespace().map(Value::str).collect()
                        } else {
                            let mut parts: Vec<Value<'a>> =
                                s.splitn(limit, sep.as_str()).map(Value::str).collect();
                            if limit == usize::MAX {
                                while parts.last().is_some_and(|p| p.to_s().is_empty()) {
                                    parts.pop();
                                }
                            }
                            parts
                        }
                    }
                };
                Value::array(parts)
            }
            "strip" => Value::str(s.trim()),
            "lstrip" => Value::str(s.trim_start()),
            "rstrip" => Value::str(s.trim_end()),
            "chomp" => match args.pos.first() {
                Some(v) => {
                    let suffix = self.text(v, line, "the argument of `chomp`")?;
                    Value::str(s.strip_suffix(suffix.as_str()).unwrap_or(&s))
                }
                None => Value::str(
                    s.strip_suffix("\r\n")
                        .or_else(|| s.strip_suffix('\n'))
                        .unwrap_or(&s),
                ),
            },
            "delete_prefix" => {
                let p = text_arg(self, 0)?;
                Value::str(s.strip_prefix(p.as_str()).unwrap_or(&s))
            }
            "delete_suffix" => {
                let p = text_arg(self, 0)?;
                Value::str(s.strip_suffix(p.as_str()).unwrap_or(&s))
            }
            "downcase" => Value::str(s.to_lowercase()),
            "upcase" => Value::str(s.to_uppercase()),
            "capitalize" => {
                let mut c = s.chars();
                Value::str(match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                    None => String::new(),
                })
            }
            "reverse" => Value::str(s.chars().rev().collect::<String>()),
            "tr" => {
                let from = expand_tr(&text_arg(self, 0)?);
                let to = expand_tr(&text_arg(self, 1)?);
                Value::str(
                    s.chars()
                        .map(|c| match from.iter().position(|f| *f == c) {
                            Some(i) => to.get(i).or(to.last()).copied().unwrap_or(c),
                            None => c,
                        })
                        .collect::<String>(),
                )
            }
            "lines" => Value::array(s.split_inclusive('\n').map(Value::str).collect()),
            "each_line" => {
                let Some(b) = args.block.clone() else {
                    return Err(invalid(line, "`each_line` needs a block"));
                };
                for l in s.split_inclusive('\n') {
                    self.yield_block(&b, vec![Value::str(l)], line)?;
                }
                recv
            }
            "chars" => Value::array(s.chars().map(|c| Value::str(c.to_string())).collect()),
            "+" => Value::str(s + &text_arg(self, 0)?),
            "*" => match arg(0) {
                Value::Int(n)
                    if n >= 0
                        && (n as usize)
                            .checked_mul(s.len())
                            .is_some_and(|len| len <= MAX_STRING) =>
                {
                    Value::str(s.repeat(n as usize))
                }
                other => {
                    return Err(invalid(
                        line,
                        format!(
                            "`String#*` needs a non-negative integer that keeps the result under 64 MiB, not {}",
                            other.inspect()
                        ),
                    ));
                }
            },
            "%" => {
                let values = match arg(0) {
                    Value::Array(a) => a.borrow().clone(),
                    v => vec![v],
                };
                Value::str(format_string(&s, &values, line)?)
            }
            "<=>" => Value::Int(s.as_str().cmp(text_arg(self, 0)?.as_str()) as i64),
            "<" | "<=" | ">" | ">=" => {
                let ord = s.as_str().cmp(text_arg(self, 0)?.as_str());
                Value::Bool(match name {
                    "<" => ord.is_lt(),
                    "<=" => ord.is_le(),
                    ">" => ord.is_gt(),
                    _ => ord.is_ge(),
                })
            }
            "==" | "eql?" => Value::Bool(match arg(0) {
                Value::Str(o) => *o == *s,
                Value::Inreplace(o) => *o.borrow() == s,
                _ => false,
            }),
            "[]" => match arg(0) {
                Value::Int(i) => {
                    let chars: Vec<char> = s.chars().collect();
                    let idx = if i < 0 { chars.len() as i64 + i } else { i };
                    match (idx >= 0).then(|| chars.get(idx as usize)).flatten() {
                        Some(c) => Value::str(c.to_string()),
                        None => Value::Nil,
                    }
                }
                Value::Str(sub) => {
                    if s.contains(&*sub) {
                        Value::Str(sub)
                    } else {
                        Value::Nil
                    }
                }
                other => {
                    return Err(unsupported(
                        line,
                        &format!("`String#[]` with {}", other.type_name()),
                        "an integer index or a substring",
                    ));
                }
            },
            "index" => {
                let p = text_arg(self, 0)?;
                match s.find(&p) {
                    Some(i) => Value::Int(s[..i].chars().count() as i64),
                    None => Value::Nil,
                }
            }
            "ljust" | "rjust" => {
                let width = match arg(0) {
                    Value::Int(n) => n.max(0) as usize,
                    _ => 0,
                };
                if width > MAX_STRING {
                    return Err(invalid(
                        line,
                        format!("`String#{name}` to more than 64 MiB"),
                    ));
                }
                let pad = match arg(1) {
                    Value::Nil => " ".to_string(),
                    v => v.to_s(),
                };
                let len = s.chars().count();
                if len >= width || pad.is_empty() {
                    Value::str(s)
                } else {
                    let fill: String = pad.chars().cycle().take(width - len).collect();
                    Value::str(if name == "ljust" {
                        s + &fill
                    } else {
                        fill + &s
                    })
                }
            }
            "match?" | "=~" | "match" => {
                let pat = match arg(0) {
                    Value::Regex(r) => match regex_literal(&r) {
                        Some(p) => p,
                        None => {
                            return Err(unsupported(
                                line,
                                &format!("regular expression matching (`/{r}/`)"),
                                "regexes without special characters",
                            ));
                        }
                    },
                    v => self.text(&v, line, "the pattern of `match?`")?,
                };
                match name {
                    "match?" => Value::Bool(s.contains(&pat)),
                    _ => match s.find(&pat) {
                        Some(i) if name == "=~" => Value::Int(s[..i].chars().count() as i64),
                        Some(_) => Value::str(pat),
                        None => Value::Nil,
                    },
                }
            }
            "count" => {
                let set: Vec<char> = expand_tr(&text_arg(self, 0)?);
                Value::Int(s.chars().filter(|c| set.contains(c)).count() as i64)
            }
            "squeeze" => {
                let mut out = String::new();
                for c in s.chars() {
                    if !out.ends_with(c) {
                        out.push(c);
                    }
                }
                Value::str(out)
            }
            _ => return self.object_method(recv, name, args, line, STRING_METHODS),
        })
    }

    fn number_method(&mut self, recv: Value<'a>, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        if let (Value::Int(a), Value::Int(b)) = (&recv, &arg0) {
            let (a, b) = (*a, *b);
            let overflow = || invalid(line, format!("integer overflow in `{a} {name} {b}`"));
            match name {
                "+" => return a.checked_add(b).map(Value::Int).ok_or_else(overflow),
                "-" => return a.checked_sub(b).map(Value::Int).ok_or_else(overflow),
                "*" => return a.checked_mul(b).map(Value::Int).ok_or_else(overflow),
                "/" | "%" | "div" if b == 0 => return Err(invalid(line, "division by zero")),
                "/" | "div" => return Ok(Value::Int(a.div_euclid(b))),
                "%" => return Ok(Value::Int(a.rem_euclid(b))),
                "**" => {
                    return u32::try_from(b)
                        .ok()
                        .and_then(|e| a.checked_pow(e))
                        .map(Value::Int)
                        .ok_or_else(overflow);
                }
                _ => {}
            }
        }
        let as_f = |v: &Value<'a>| match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        };
        let a = as_f(&recv).unwrap_or(0.0);
        let numeric_arg = || {
            as_f(&arg0).ok_or_else(|| {
                invalid(
                    line,
                    format!("`{name}` needs a number, not {}", arg0.inspect()),
                )
            })
        };
        Ok(match name {
            "+" => Value::Float(a + numeric_arg()?),
            "-" => Value::Float(a - numeric_arg()?),
            "*" => Value::Float(a * numeric_arg()?),
            "/" => Value::Float(a / numeric_arg()?),
            "**" => Value::Float(a.powf(numeric_arg()?)),
            "<" => Value::Bool(a < numeric_arg()?),
            "<=" => Value::Bool(a <= numeric_arg()?),
            ">" => Value::Bool(a > numeric_arg()?),
            ">=" => Value::Bool(a >= numeric_arg()?),
            "<=>" => Value::Int(a.partial_cmp(&numeric_arg()?).map_or(0, |o| o as i64)),
            "-@" => match recv {
                Value::Int(i) => Value::Int(-i),
                _ => Value::Float(-a),
            },
            "to_i" | "to_int" | "floor" | "truncate" => Value::Int(a.floor() as i64),
            "ceil" => Value::Int(a.ceil() as i64),
            "round" => Value::Int(a.round() as i64),
            "to_f" => Value::Float(a),
            "abs" => match recv {
                Value::Int(i) => Value::Int(i.abs()),
                _ => Value::Float(a.abs()),
            },
            "zero?" => Value::Bool(a == 0.0),
            "positive?" => Value::Bool(a > 0.0),
            "negative?" => Value::Bool(a < 0.0),
            "even?" => Value::Bool(matches!(recv, Value::Int(i) if i % 2 == 0)),
            "odd?" => Value::Bool(matches!(recv, Value::Int(i) if i % 2 != 0)),
            "succ" | "next" => Value::Int(a as i64 + 1),
            "pred" => Value::Int(a as i64 - 1),
            "times" => {
                let Some(b) = args.block.clone() else {
                    return Err(invalid(line, "`times` needs a block"));
                };
                for i in 0..(a as i64) {
                    self.yield_block(&b, vec![Value::Int(i)], line)?;
                }
                recv
            }
            _ => return self.object_method(
                recv,
                name,
                args,
                line,
                "+, -, *, /, %, **, <, <=, >, >=, <=>, to_s, to_i, to_f, abs, round, zero?, times",
            ),
        })
    }

    fn array_method(&mut self, recv: Value<'a>, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let Value::Array(arr) = &recv else {
            unreachable!("array_method on non-array")
        };
        if matches!(name, "[]" | "slice")
            && let Some(Value::Range(range)) = args.pos.first()
        {
            let items = arr.borrow();
            return Ok(match range_bounds(range, items.len()) {
                Some((start, end)) => Value::array(items[start..end].to_vec()),
                None => Value::Nil,
            });
        }
        let items: Vec<Value<'a>> = arr.borrow().clone();
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        let block = args.block.clone();
        let need_block = || {
            block
                .clone()
                .ok_or_else(|| invalid(line, format!("`Array#{name}` needs a block")))
        };
        let other_items = |v: &Value<'a>| -> Result<Vec<Value<'a>>, Flow<'a>> {
            match v {
                Value::Array(a) => Ok(a.borrow().clone()),
                other => Err(invalid(
                    line,
                    format!("`Array#{name}` needs an array, not {}", other.type_name()),
                )),
            }
        };
        Ok(match name {
            "length" | "size" => Value::Int(items.len() as i64),
            "count" => match (&block, args.pos.first()) {
                (Some(b), _) => {
                    let mut n = 0;
                    for i in items {
                        if self.yield_block(b, vec![i], line)?.truthy() {
                            n += 1;
                        }
                    }
                    Value::Int(n)
                }
                (None, Some(v)) => {
                    Value::Int(items.iter().filter(|i| i.eq_value(v)).count() as i64)
                }
                (None, None) => Value::Int(items.len() as i64),
            },
            "empty?" => Value::Bool(items.is_empty()),
            "any?" | "all?" | "none?" => {
                let mut results = Vec::with_capacity(items.len());
                for i in items {
                    results.push(match &block {
                        Some(b) => self.yield_block(b, vec![i], line)?.truthy(),
                        None => match args.pos.first() {
                            Some(p) => self.case_eq(p, &i),
                            None => i.truthy(),
                        },
                    });
                }
                Value::Bool(match name {
                    "any?" => results.iter().any(|r| *r),
                    "all?" => results.iter().all(|r| *r),
                    _ => !results.iter().any(|r| *r),
                })
            }
            "second" | "third" | "fourth" | "fifth" => {
                let at = ["second", "third", "fourth", "fifth"]
                    .iter()
                    .position(|n| *n == name)
                    .unwrap_or(0)
                    + 1;
                items.get(at).cloned().unwrap_or(Value::Nil)
            }
            "first" | "last" => match arg0 {
                Value::Int(n) => {
                    let n = (n.max(0) as usize).min(items.len());
                    let slice = if name == "first" {
                        &items[..n]
                    } else {
                        &items[items.len() - n..]
                    };
                    Value::array(slice.to_vec())
                }
                _ => (if name == "first" {
                    items.first()
                } else {
                    items.last()
                })
                .cloned()
                .unwrap_or(Value::Nil),
            },
            "each" => {
                let b = need_block()?;
                for i in items {
                    self.yield_block(&b, vec![i], line)?;
                }
                recv
            }
            "each_with_index" => {
                let b = need_block()?;
                for (n, i) in items.into_iter().enumerate() {
                    self.yield_block(&b, vec![i, Value::Int(n as i64)], line)?;
                }
                recv
            }
            "each_with_object" => {
                let b = need_block()?;
                for i in items {
                    self.yield_block(&b, vec![i, arg0.clone()], line)?;
                }
                arg0
            }
            "map" | "collect" | "flat_map" | "filter_map" | "select" | "filter" | "reject"
            | "find" | "detect" | "find_index" | "sort_by" | "partition" | "group_by" => {
                let b = need_block()?;
                let mut out = Vec::new();
                let mut keyed = Vec::new();
                for (n, i) in items.into_iter().enumerate() {
                    let r = self.yield_block(&b, vec![i.clone()], line)?;
                    match name {
                        "map" | "collect" => out.push(r),
                        "flat_map" => match r {
                            Value::Array(a) => out.extend(a.borrow().iter().cloned()),
                            other => out.push(other),
                        },
                        "filter_map" => {
                            if r.truthy() {
                                out.push(r);
                            }
                        }
                        "select" | "filter" => {
                            if r.truthy() {
                                out.push(i);
                            }
                        }
                        "reject" => {
                            if !r.truthy() {
                                out.push(i);
                            }
                        }
                        "find" | "detect" => {
                            if r.truthy() {
                                return Ok(i);
                            }
                        }
                        "find_index" => {
                            if r.truthy() {
                                return Ok(Value::Int(n as i64));
                            }
                        }
                        _ => keyed.push((r, i)),
                    }
                }
                match name {
                    "find" | "detect" | "find_index" => Value::Nil,
                    "sort_by" => {
                        let mut err = None;
                        keyed.sort_by(|(a, _), (b, _)| match compare_values(a, b) {
                            Some(o) => o,
                            None => {
                                err.get_or_insert(());
                                std::cmp::Ordering::Equal
                            }
                        });
                        if err.is_some() {
                            return Err(invalid(line, "`sort_by` keys cannot be compared"));
                        }
                        Value::array(keyed.into_iter().map(|(_, v)| v).collect())
                    }
                    "partition" => {
                        let (yes, no): (Vec<_>, Vec<_>) =
                            keyed.into_iter().partition(|(k, _)| k.truthy());
                        Value::array(vec![
                            Value::array(yes.into_iter().map(|(_, v)| v).collect()),
                            Value::array(no.into_iter().map(|(_, v)| v).collect()),
                        ])
                    }
                    "group_by" => {
                        let mut groups: Vec<(Value<'a>, Value<'a>)> = Vec::new();
                        for (k, v) in keyed {
                            match groups.iter().find(|(g, _)| g.eq_value(&k)) {
                                Some((_, Value::Array(a))) => a.borrow_mut().push(v),
                                _ => groups.push((k, Value::array(vec![v]))),
                            }
                        }
                        Value::hash(groups)
                    }
                    _ => Value::array(out),
                }
            }
            "index" if block.is_none() => match items.iter().position(|i| i.eq_value(&arg0)) {
                Some(n) => Value::Int(n as i64),
                None => Value::Nil,
            },
            "include?" | "member?" => Value::Bool(items.iter().any(|i| i.eq_value(&arg0))),
            "join" => {
                let sep = match &arg0 {
                    Value::Nil => String::new(),
                    v => v.to_s(),
                };
                let mut flat = Vec::new();
                flatten_into(&items, &mut flat, 0).map_err(|e| invalid(line, e))?;
                Value::str(flat.iter().map(Value::to_s).collect::<Vec<_>>().join(&sep))
            }
            "flatten" => {
                let mut flat = Vec::new();
                flatten_into(&items, &mut flat, 0).map_err(|e| invalid(line, e))?;
                Value::array(flat)
            }
            "compact" => Value::array(
                items
                    .into_iter()
                    .filter(|i| !matches!(i, Value::Nil))
                    .collect(),
            ),
            "uniq" => {
                let mut out: Vec<Value<'a>> = Vec::new();
                for i in items {
                    if !out.iter().any(|o| o.eq_value(&i)) {
                        out.push(i);
                    }
                }
                Value::array(out)
            }
            "sort" | "min" | "max" => {
                let mut sorted = items;
                let mut ok = true;
                sorted.sort_by(|a, b| {
                    compare_values(a, b).unwrap_or_else(|| {
                        ok = false;
                        std::cmp::Ordering::Equal
                    })
                });
                if !ok {
                    return Err(invalid(
                        line,
                        format!("`Array#{name}` cannot compare these elements"),
                    ));
                }
                match name {
                    "min" => sorted.first().cloned().unwrap_or(Value::Nil),
                    "max" => sorted.last().cloned().unwrap_or(Value::Nil),
                    _ => Value::array(sorted),
                }
            }
            "reverse" => Value::array(items.into_iter().rev().collect()),
            "take" | "drop" => {
                let n = match arg0 {
                    Value::Int(n) => (n.max(0) as usize).min(items.len()),
                    _ => return Err(invalid(line, format!("`Array#{name}` needs an integer"))),
                };
                Value::array(if name == "take" {
                    items[..n].to_vec()
                } else {
                    items[n..].to_vec()
                })
            }
            "sum" => {
                let mut acc = match args.pos.first() {
                    Some(v) => v.clone(),
                    None => Value::Int(0),
                };
                for i in items {
                    acc = self.call_method(
                        acc,
                        "+",
                        Args {
                            pos: vec![i],
                            ..Args::default()
                        },
                        line,
                    )?;
                }
                acc
            }
            "inject" | "reduce" => {
                let mut it = items.into_iter();
                let (mut acc, op) = match (&block, args.pos.as_slice()) {
                    (_, [Value::Sym(op)]) => (it.next().unwrap_or(Value::Nil), Some(op.clone())),
                    (_, [init, Value::Sym(op)]) => (init.clone(), Some(op.clone())),
                    (Some(_), [init]) => (init.clone(), None),
                    (Some(_), []) => (it.next().unwrap_or(Value::Nil), None),
                    _ => {
                        return Err(invalid(
                            line,
                            format!("`{name}` needs a block or an operator symbol"),
                        ));
                    }
                };
                for i in it {
                    acc = match (&op, &block) {
                        (Some(op), _) => self.call_method(
                            acc,
                            op,
                            Args {
                                pos: vec![i],
                                ..Args::default()
                            },
                            line,
                        )?,
                        (None, Some(b)) => self.yield_block(b, vec![acc, i], line)?,
                        (None, None) => unreachable!("checked above"),
                    };
                }
                acc
            }
            "+" => {
                let mut out = items;
                out.extend(other_items(&arg0)?);
                Value::array(out)
            }
            "-" => {
                let other = other_items(&arg0)?;
                Value::array(
                    items
                        .into_iter()
                        .filter(|i| !other.iter().any(|o| o.eq_value(i)))
                        .collect(),
                )
            }
            "&" => {
                let other = other_items(&arg0)?;
                Value::array(
                    items
                        .into_iter()
                        .filter(|i| other.iter().any(|o| o.eq_value(i)))
                        .collect(),
                )
            }
            "|" => {
                let mut out: Vec<Value<'a>> = Vec::new();
                for i in items.into_iter().chain(other_items(&arg0)?) {
                    if !out.iter().any(|o| o.eq_value(&i)) {
                        out.push(i);
                    }
                }
                Value::array(out)
            }
            "*" => match &arg0 {
                Value::Str(sep) => {
                    Value::str(items.iter().map(Value::to_s).collect::<Vec<_>>().join(sep))
                }
                _ => {
                    return Err(unsupported(
                        line,
                        "`Array#*` with a number",
                        "`array * \"sep\"`",
                    ));
                }
            },
            "<<" | "push" | "append" => {
                arr.borrow_mut().extend(args.pos.iter().cloned());
                recv
            }
            "unshift" | "prepend" => {
                let mut b = arr.borrow_mut();
                for (n, v) in args.pos.iter().enumerate() {
                    b.insert(n, v.clone());
                }
                drop(b);
                recv
            }
            "concat" => {
                for a in &args.pos {
                    let more = other_items(a)?;
                    arr.borrow_mut().extend(more);
                }
                recv
            }
            "delete" => {
                arr.borrow_mut().retain(|i| !i.eq_value(&arg0));
                arg0
            }
            "pop" => arr.borrow_mut().pop().unwrap_or(Value::Nil),
            "shift" => {
                let mut b = arr.borrow_mut();
                if b.is_empty() {
                    Value::Nil
                } else {
                    b.remove(0)
                }
            }
            "[]" | "at" | "fetch" => match arg0 {
                Value::Int(i) => {
                    let idx = if i < 0 { items.len() as i64 + i } else { i };
                    match (idx >= 0).then(|| items.get(idx as usize)).flatten() {
                        Some(v) => v.clone(),
                        None if name == "fetch" => match args.pos.get(1) {
                            Some(d) => d.clone(),
                            None => {
                                return Err(invalid(
                                    line,
                                    format!(
                                        "index {i} is outside the array of {} elements",
                                        items.len()
                                    ),
                                ));
                            }
                        },
                        None => Value::Nil,
                    }
                }
                other => {
                    return Err(unsupported(
                        line,
                        &format!("`Array#[]` with {}", other.type_name()),
                        "an integer index",
                    ));
                }
            },
            "[]=" => match (args.pos.first(), args.pos.get(1)) {
                (Some(Value::Int(i)), Some(v)) => {
                    let mut b = arr.borrow_mut();
                    let idx = if *i < 0 { b.len() as i64 + i } else { *i };
                    if idx < 0 {
                        return Err(invalid(line, format!("index {i} is outside the array")));
                    }
                    let idx = idx as usize;
                    if idx >= b.len() {
                        b.resize(idx + 1, Value::Nil);
                    }
                    b[idx] = v.clone();
                    v.clone()
                }
                _ => return Err(invalid(line, "`array[i] = v` needs an integer index")),
            },
            "dig" => {
                let mut cur = recv.clone();
                for k in &args.pos {
                    cur = self.call_method(
                        cur,
                        "[]",
                        Args {
                            pos: vec![k.clone()],
                            ..Args::default()
                        },
                        line,
                    )?;
                    if matches!(cur, Value::Nil) {
                        break;
                    }
                }
                cur
            }
            "to_a" | "entries" => recv,
            "to_h" => {
                let mut pairs = Vec::new();
                for i in items {
                    match i {
                        Value::Array(p) if p.borrow().len() == 2 => {
                            let p = p.borrow();
                            hash_insert(&mut pairs, p[0].clone(), p[1].clone());
                        }
                        other => {
                            return Err(invalid(
                                line,
                                format!(
                                    "`to_h` needs [key, value] pairs, found {}",
                                    other.inspect()
                                ),
                            ));
                        }
                    }
                }
                Value::hash(pairs)
            }
            "zip" => {
                let other = other_items(&arg0)?;
                Value::array(
                    items
                        .into_iter()
                        .enumerate()
                        .map(|(n, i)| {
                            Value::array(vec![i, other.get(n).cloned().unwrap_or(Value::Nil)])
                        })
                        .collect(),
                )
            }
            "==" => Value::Bool(recv.eq_value(&arg0)),
            _ => return self.object_method(recv, name, args, line, ARRAY_METHODS),
        })
    }

    fn hash_method(&mut self, recv: Value<'a>, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let Value::Hash(h) = &recv else {
            unreachable!("hash_method on non-hash")
        };
        let pairs: Vec<(Value<'a>, Value<'a>)> = h.borrow().clone();
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        let block = args.block.clone();
        let need_block = || {
            block
                .clone()
                .ok_or_else(|| invalid(line, format!("`Hash#{name}` needs a block")))
        };
        Ok(match name {
            "[]" => recv.hash_get(&arg0).unwrap_or(Value::Nil),
            "[]=" | "store" => {
                let v = args.pos.get(1).cloned().unwrap_or(Value::Nil);
                hash_insert(&mut h.borrow_mut(), arg0, v.clone());
                v
            }
            "fetch" => match recv.hash_get(&arg0) {
                Some(v) => v,
                None => match (args.pos.get(1), &block) {
                    (Some(d), _) => d.clone(),
                    (None, Some(b)) => self.yield_block(b, vec![arg0], line)?,
                    (None, None) => {
                        return Err(invalid(
                            line,
                            format!("key {} not found in {}", arg0.inspect(), recv.inspect()),
                        ));
                    }
                },
            },
            "key?" | "has_key?" | "include?" | "member?" => {
                Value::Bool(recv.hash_get(&arg0).is_some())
            }
            "value?" | "has_value?" => Value::Bool(pairs.iter().any(|(_, v)| v.eq_value(&arg0))),
            "keys" => Value::array(pairs.into_iter().map(|(k, _)| k).collect()),
            "values" => Value::array(pairs.into_iter().map(|(_, v)| v).collect()),
            "values_at" => Value::array(
                args.pos
                    .iter()
                    .map(|k| recv.hash_get(k).unwrap_or(Value::Nil))
                    .collect(),
            ),
            "length" | "size" | "count" if block.is_none() => Value::Int(pairs.len() as i64),
            "empty?" => Value::Bool(pairs.is_empty()),
            "each" | "each_pair" => {
                let b = need_block()?;
                for (k, v) in pairs {
                    self.yield_block(&b, vec![Value::array(vec![k, v])], line)?;
                }
                recv
            }
            "map" | "collect" | "flat_map" | "filter_map" | "select" | "filter" | "reject"
            | "find" | "detect" | "any?" | "all?" | "count" | "transform_values"
            | "transform_keys" | "sort_by" | "each_with_index" => {
                let b = need_block()?;
                let mut out = Vec::new();
                let mut kept = Vec::new();
                for (n, (k, v)) in pairs.into_iter().enumerate() {
                    let r = match name {
                        "transform_values" => self.yield_block(&b, vec![v.clone()], line)?,
                        "transform_keys" => self.yield_block(&b, vec![k.clone()], line)?,
                        "each_with_index" => self.yield_block(
                            &b,
                            vec![
                                Value::array(vec![k.clone(), v.clone()]),
                                Value::Int(n as i64),
                            ],
                            line,
                        )?,
                        _ => self.yield_block(
                            &b,
                            vec![Value::array(vec![k.clone(), v.clone()])],
                            line,
                        )?,
                    };
                    match name {
                        "map" | "collect" => out.push(r),
                        "flat_map" => match r {
                            Value::Array(a) => out.extend(a.borrow().iter().cloned()),
                            other => out.push(other),
                        },
                        "filter_map" if r.truthy() => out.push(r),
                        "select" | "filter" if r.truthy() => kept.push((k, v)),
                        "reject" if !r.truthy() => kept.push((k, v)),
                        "find" | "detect" if r.truthy() => return Ok(Value::array(vec![k, v])),
                        "any?" if r.truthy() => return Ok(Value::Bool(true)),
                        "all?" if !r.truthy() => return Ok(Value::Bool(false)),
                        "count" if r.truthy() => out.push(r),
                        "transform_values" => kept.push((k, r)),
                        "transform_keys" => kept.push((r, v)),
                        "sort_by" => out.push(Value::array(vec![r, Value::array(vec![k, v])])),
                        _ => {}
                    }
                }
                match name {
                    "select" | "filter" | "reject" | "transform_values" | "transform_keys" => {
                        Value::hash(kept)
                    }
                    "find" | "detect" => Value::Nil,
                    "any?" => Value::Bool(false),
                    "all?" => Value::Bool(true),
                    "count" => Value::Int(out.len() as i64),
                    "each_with_index" => recv,
                    "sort_by" => {
                        let keyed = Value::array(out);
                        let sorted = self.array_method(
                            keyed,
                            "sort_by",
                            Args {
                                block: Some(BlockArg::Sym(Rc::from("first"))),
                                ..Args::default()
                            },
                            line,
                        )?;
                        self.array_method(
                            sorted,
                            "map",
                            Args {
                                block: Some(BlockArg::Sym(Rc::from("last"))),
                                ..Args::default()
                            },
                            line,
                        )?
                    }
                    _ => Value::array(out),
                }
            }
            "each_with_object" => {
                let b = need_block()?;
                for (k, v) in pairs {
                    self.yield_block(&b, vec![Value::array(vec![k, v]), arg0.clone()], line)?;
                }
                arg0
            }
            "merge" | "merge!" | "update" => {
                let mut out = if name == "merge" { pairs } else { Vec::new() };
                for other in args.all() {
                    match other {
                        Value::Hash(o) => {
                            for (k, v) in o.borrow().iter() {
                                if name == "merge" {
                                    hash_insert(&mut out, k.clone(), v.clone());
                                } else {
                                    hash_insert(&mut h.borrow_mut(), k.clone(), v.clone());
                                }
                            }
                        }
                        other => {
                            return Err(invalid(
                                line,
                                format!("`Hash#{name}` needs a hash, not {}", other.type_name()),
                            ));
                        }
                    }
                }
                if name == "merge" {
                    Value::hash(out)
                } else {
                    recv
                }
            }
            "delete" => {
                let mut b = h.borrow_mut();
                match b.iter().position(|(k, _)| k.eq_value(&arg0)) {
                    Some(i) => b.remove(i).1,
                    None => Value::Nil,
                }
            }
            "slice" => Value::hash(
                pairs
                    .into_iter()
                    .filter(|(k, _)| args.pos.iter().any(|a| a.eq_value(k)))
                    .collect(),
            ),
            "except" => Value::hash(
                pairs
                    .into_iter()
                    .filter(|(k, _)| !args.pos.iter().any(|a| a.eq_value(k)))
                    .collect(),
            ),
            "compact" => Value::hash(
                pairs
                    .into_iter()
                    .filter(|(_, v)| !matches!(v, Value::Nil))
                    .collect(),
            ),
            "dig" => {
                let mut cur = recv.clone();
                for k in &args.pos {
                    cur = self.call_method(
                        cur,
                        "[]",
                        Args {
                            pos: vec![k.clone()],
                            ..Args::default()
                        },
                        line,
                    )?;
                    if matches!(cur, Value::Nil) {
                        break;
                    }
                }
                cur
            }
            "to_h" => recv,
            "to_a" => Value::array(
                pairs
                    .into_iter()
                    .map(|(k, v)| Value::array(vec![k, v]))
                    .collect(),
            ),
            "invert" => Value::hash(pairs.into_iter().map(|(k, v)| (v, k)).collect()),
            "key" => pairs
                .into_iter()
                .find(|(_, v)| v.eq_value(&arg0))
                .map_or(Value::Nil, |(k, _)| k),
            "==" => Value::Bool(recv.eq_value(&arg0)),
            _ => return self.object_method(recv, name, args, line, HASH_METHODS),
        })
    }

    fn version_method(
        &mut self,
        recv: Value<'a>,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let v = recv.to_s();
        let parts: Vec<&str> = v.split(['.', '-', '_', '+']).collect();
        let part = |i: usize| {
            parts
                .get(i)
                .map_or(Value::Nil, |p| Value::Version(Rc::from(*p)))
        };
        let cmp_arg = |me: &Self| -> Result<std::cmp::Ordering, Flow<'a>> {
            match args.pos.first() {
                Some(Value::Sym(s)) => match macos_release(s) {
                    Some(rel) => {
                        let mut it = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
                        let cur = (it.next().unwrap_or(0), it.next().unwrap_or(0));
                        Ok(compare_macos(cur, rel))
                    }
                    None => Err(invalid(
                        line,
                        format!(
                            "cannot compare a version with `:{s}`; use a macOS release name such as `:sonoma`"
                        ),
                    )),
                },
                Some(o) => Ok(compare_versions(
                    &v,
                    &me.text(o, line, "the version to compare with")?,
                )),
                None => Err(invalid(line, format!("`Version#{name}` needs an argument"))),
            }
        };
        Ok(match name {
            "to_s" | "to_str" => Value::str(&v),
            "major" => part(0),
            "minor" => part(1),
            "patch" => part(2),
            "major_minor" => Value::Version(Rc::from(
                parts.iter().take(2).copied().collect::<Vec<_>>().join("."),
            )),
            "major_minor_patch" => Value::Version(Rc::from(
                parts.iter().take(3).copied().collect::<Vec<_>>().join("."),
            )),
            "csv" => Value::array(v.split(',').map(|p| Value::Version(Rc::from(p))).collect()),
            "before_comma" => Value::Version(Rc::from(v.split(',').next().unwrap_or(""))),
            "after_comma" => Value::Version(Rc::from(v.split_once(',').map_or("", |(_, b)| b))),
            "before_colon" => Value::Version(Rc::from(v.split(':').next().unwrap_or(""))),
            "after_colon" => Value::Version(Rc::from(v.split_once(':').map_or("", |(_, b)| b))),
            "no_dots" => Value::Version(Rc::from(v.replace('.', ""))),
            "no_hyphens" => Value::Version(Rc::from(v.replace('-', ""))),
            "dots_to_underscores" => Value::Version(Rc::from(v.replace('.', "_"))),
            "dots_to_hyphens" => Value::Version(Rc::from(v.replace('.', "-"))),
            "dots_to_slashes" => Value::Version(Rc::from(v.replace('.', "/"))),
            "hyphens_to_dots" => Value::Version(Rc::from(v.replace('-', "."))),
            "underscores_to_dots" => Value::Version(Rc::from(v.replace('_', "."))),
            "latest?" => Value::Bool(v == "latest"),
            "head?" => Value::Bool(v.starts_with("HEAD")),
            "<=>" => Value::Int(cmp_arg(self)? as i64),
            "<" => Value::Bool(cmp_arg(self)?.is_lt()),
            "<=" => Value::Bool(cmp_arg(self)?.is_le()),
            ">" => Value::Bool(cmp_arg(self)?.is_gt()),
            ">=" => Value::Bool(cmp_arg(self)?.is_ge()),
            "==" | "eql?" => Value::Bool(cmp_arg(self)?.is_eq()),
            "!=" => Value::Bool(!cmp_arg(self)?.is_eq()),
            // A cask `version` is also a String.
            _ => return self.string_method(Value::str(&v), name, args, line),
        })
    }

    fn module_method(&mut self, m: &'static str, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        Ok(match (m, name) {
            ("T", "unsafe" | "must" | "let" | "cast" | "bind" | "assert_type!") => arg0,
            // brew's Language::Node helpers are std_npm_args with a prefix,
            // or without one for a local install.
            ("Language::Node", "std_npm_install_args" | "local_npm_install_args") => {
                let mut kw = vec![(
                    Value::Sym("prefix".into()),
                    if name == "local_npm_install_args" {
                        Value::Bool(false)
                    } else {
                        arg0.clone()
                    },
                )];
                if let Some(ignore) = args.kw("ignore_scripts") {
                    kw.push((Value::Sym("ignore_scripts".into()), ignore));
                }
                let call = Args {
                    kw: Some(Value::hash(kw)),
                    ..Args::default()
                };
                return self.call_fn("std_npm_args", call, line, &Scope::root());
            }
            ("Regexp", "new" | "compile") => {
                let source = match &arg0 {
                    Value::Regex(src) => src.to_string(),
                    other => other.to_s(),
                };
                let ignore_case = match args.pos.get(1) {
                    Some(Value::Int(options)) => options & 1 != 0,
                    Some(Value::Bool(true)) => true,
                    _ => false,
                };
                Value::Regex(
                    if ignore_case {
                        format!("(?i){source}")
                    } else {
                        source
                    }
                    .as_str()
                    .into(),
                )
            }
            ("Regexp", "escape" | "quote") => Value::str(regex::escape(&arg0.to_s())),
            ("Regexp", "union") => {
                let parts: Vec<Value<'a>> = match &arg0 {
                    Value::Array(items) => items.borrow().clone(),
                    _ => args.pos.clone(),
                };
                let sources: Vec<String> = parts
                    .iter()
                    .map(|p| match p {
                        Value::Regex(src) => src.to_string(),
                        other => regex::escape(&other.to_s()),
                    })
                    .collect();
                Value::Regex(sources.join("|").as_str().into())
            }
            ("JSON", "parse") => {
                let text = arg0.to_s();
                let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
                    invalid(
                        line,
                        format!("JSON.parse: the text is not valid JSON ({e})"),
                    )
                })?;
                Value::from_json(&json)
            }
            ("JSON", "generate" | "dump") => Value::str(arg0.to_plain_json().to_string()),
            ("JSON", "pretty_generate") => {
                Value::str(serde_json::to_string_pretty(&arg0.to_plain_json()).unwrap_or_default())
            }
            ("T", _) => Value::Nil,
            ("OS", "mac?") => Value::Bool(self.is_mac()),
            ("OS", "linux?") => Value::Bool(!self.is_mac()),
            ("OS", "kernel_name") => Value::str(if self.is_mac() { "Darwin" } else { "Linux" }),
            ("OS", "report") => Value::str(match (self.host.os, self.host.macos_version) {
                (Os::Macos, Some((a, b))) => format!("macOS {a}.{b}"),
                (Os::Macos, None) => "macOS".to_string(),
                (Os::Linux, _) => "Linux".to_string(),
            }),
            ("Hardware::CPU", "arm?") => Value::Bool(self.is_arm()),
            ("Hardware::CPU", "intel?") => Value::Bool(!self.is_arm()),
            ("Hardware::CPU", "is_64_bit?") => Value::Bool(true),
            ("Hardware::CPU", "is_32_bit?" | "ppc?") => Value::Bool(false),
            ("Hardware::CPU", "in_rosetta2?") => Value::Bool(self.host.rosetta),
            ("Hardware::CPU", "avx2?") => Value::Bool(!self.is_arm() && self.host.avx2),
            ("Hardware::CPU", "physical_cpu_arm64?") => {
                Value::Bool(self.is_arm() || self.host.rosetta)
            }
            ("Hardware::CPU", "arch") => Value::sym(if self.is_arm() { "arm64" } else { "x86_64" }),
            ("Hardware::CPU", "type") => Value::sym(if self.is_arm() { "arm" } else { "intel" }),
            ("MacOS", "version" | "full_version") => {
                Value::Version(Rc::from(match self.host.macos_version {
                    Some((a, b)) if self.is_mac() => format!("{a}.{b}"),
                    _ => "0".to_string(),
                }))
            }
            ("Formula", "[]") => Value::FormulaRef(Rc::from(
                self.text(&arg0, line, "the formula name in `Formula[...]`")?
                    .as_str(),
            )),
            ("Version", "new") => Value::Version(Rc::from(
                self.text(&arg0, line, "the argument of `Version.new`")?
                    .as_str(),
            )),
            ("Pathname", "new") => {
                Value::path(self.text(&arg0, line, "the argument of `Pathname.new`")?)
            }
            ("Array", "new") => Value::array(Vec::new()),
            ("Hash", "new") => Value::hash(Vec::new()),
            ("String", "new") => Value::str(arg0.to_s()),
            (crate::steps::TEMPLATE_VERSION, "major" | "major_minor") => {
                Value::str(format!("{{{{version.{name}}}}}"))
            }
            // brew's `Utils::Shell.export_value` for the user's `$SHELL`.
            ("Utils::Shell", "export_value") => {
                let key = arg0.to_s();
                let value = args.pos.get(1).map(Value::to_s).unwrap_or_default();
                // Ruby's `Shellwords.escape`, keeping `~` for tilde expansion.
                let quoted: String = value
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || "_-.,:+/@~\n".contains(c) {
                            c.to_string()
                        } else {
                            format!("\\{c}")
                        }
                    })
                    .collect::<String>()
                    .replace('\n', "'\n'")
                    // While loading, paths start with the API placeholders,
                    // which must stay intact for `caveats`.
                    .replace("\\$HOMEBREW_PREFIX", "$HOMEBREW_PREFIX")
                    .replace("\\$HOMEBREW_CELLAR", "$HOMEBREW_CELLAR");
                let shell = std::env::var("SHELL").unwrap_or_default();
                let shell = shell.rsplit('/').next().unwrap_or("");
                Value::str(match shell {
                    "fish" => format!("set -gx {key} {quoted}"),
                    "csh" | "tcsh" => format!("setenv {key} {};", quoted.replace("'\n'", "'\\\n'")),
                    _ => format!("export {key}={quoted}"),
                })
            }
            // brew's `BuildOptions#with?`: no options are passed, so an option is
            // on only when the formula declares `without-<name>` (a default-on
            // option, also added by `:recommended` dependencies).
            ("BuildOptions", "with?" | "without?") => {
                let option = arg0.to_s();
                let option = option.trim_start_matches("--");
                let options = match &self.dsl {
                    Dsl::Formula(st) => st.option_flags(),
                    _ => Vec::new(),
                };
                let on = options
                    .iter()
                    .any(|flag| *flag == format!("--without-{option}"))
                    && !options
                        .iter()
                        .any(|flag| *flag == format!("--with-{option}"));
                Value::Bool(if name == "with?" { on } else { !on })
            }
            ("BuildOptions", "include?" | "head?" | "universal?" | "devel?") => Value::Bool(false),
            ("BuildOptions", "stable?" | "bottle?") => Value::Bool(true),
            ("BuildOptions", "used_options" | "unused_options") => Value::array(Vec::new()),
            ("ENV", _) => return self.env_method(name, args, line),
            ("Dir" | "File" | "FileUtils" | "Utils" | "Pathname", _) => {
                return self.fs_module_method(m, name, args, line);
            }
            (_, "==" | "===" | "!=" | "to_s" | "name" | "inspect") => {
                return self.object_method(Value::Module(m), name, args, line, "");
            }
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`{m}.{name}`"),
                    module_supported(m),
                ));
            }
        })
    }

    pub(crate) fn env_get(&self, key: &str) -> Option<String> {
        self.env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .or_else(|| {
                // A build's environment is complete; nothing is inherited.
                if self.install.is_some_and(|ctx| ctx.clean_env) {
                    None
                } else {
                    std::env::var(key).ok()
                }
            })
    }

    pub(crate) fn env_set(&mut self, key: String, value: String) {
        self.env.retain(|(k, _)| *k != key);
        self.env.push((key, value));
    }

    fn env_method(&mut self, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        let key = |me: &Self, i: usize| -> Result<String, Flow<'a>> {
            match args.pos.get(i) {
                Some(v) => me.text(v, line, &format!("the variable name in `ENV.{name}`")),
                None => Err(invalid(line, format!("`ENV.{name}` needs a variable name"))),
            }
        };
        Ok(match name {
            "[]" => self.env_get(&key(self, 0)?).map_or(Value::Nil, Value::str),
            "fetch" => match self.env_get(&key(self, 0)?) {
                Some(v) => Value::str(v),
                None => match args.pos.get(1) {
                    Some(d) => d.clone(),
                    None => {
                        return Err(invalid(
                            line,
                            format!("environment variable `{}` is not set", key(self, 0)?),
                        ));
                    }
                },
            },
            "key?" | "has_key?" | "include?" => Value::Bool(self.env_get(&key(self, 0)?).is_some()),
            "[]=" | "store" => {
                let k = key(self, 0)?;
                let v = args.pos.get(1).cloned().unwrap_or(Value::Nil);
                if matches!(v, Value::Nil) {
                    self.env_set(k, String::new());
                } else {
                    self.env_set(k, v.to_s());
                }
                v
            }
            "delete" => {
                let k = key(self, 0)?;
                let old = self.env_get(&k);
                self.env_set(k, String::new());
                old.map_or(Value::Nil, Value::str)
            }
            "prepend_path" | "append_path" | "prepend" | "append" => {
                let k = key(self, 0)?;
                let v = args.pos.get(1).map(Value::to_s).unwrap_or_default();
                let sep = match args.pos.get(2) {
                    Some(s) => s.to_s(),
                    None if name.ends_with("_path") => ":".to_string(),
                    None => " ".to_string(),
                };
                let new = match self.env_get(&k).filter(|c| !c.is_empty()) {
                    Some(cur) if name.starts_with("prepend") => format!("{v}{sep}{cur}"),
                    Some(cur) => format!("{cur}{sep}{v}"),
                    None => v,
                };
                self.env_set(k, new);
                Value::Nil
            }
            // Superenv build tuning; meaningless for prebuilt binaries.
            "deparallelize"
            | "permit_arch_flags"
            | "runtime_cpu_detection"
            | "cxx11"
            | "libcxx"
            | "O0"
            | "O1"
            | "O3"
            | "refurbish_args"
            | "permit_weak_imports"
            | "llvm_clang"
            | "clang" => Value::Nil,
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`ENV.{name}`"),
                    "ENV[], ENV[]=, fetch, key?, delete, prepend_path, append_path, prepend, append",
                ));
            }
        })
    }

    fn formula_ref_method(&mut self, formula: &str, name: &str, line: usize) -> R<'a> {
        let opt = self.prefix.join("opt").join(formula);
        let sub = match name {
            "opt_prefix" | "prefix" => "",
            "opt_bin" | "bin" => "bin",
            "opt_lib" | "lib" => "lib",
            "opt_include" | "include" => "include",
            "opt_libexec" | "libexec" => "libexec",
            "opt_share" | "share" => "share",
            "opt_sbin" | "sbin" => "sbin",
            "opt_frameworks" | "frameworks" => "Frameworks",
            "opt_pkgshare" | "pkgshare" => return Ok(Value::path(opt.join("share").join(formula))),
            "name" | "to_s" => return Ok(Value::str(formula)),
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`Formula[\"{formula}\"].{name}`"),
                    "opt_prefix, opt_bin, opt_lib, opt_include, opt_libexec, opt_share, opt_sbin, opt_pkgshare, opt_frameworks, name",
                ));
            }
        };
        Ok(Value::path(if sub.is_empty() {
            opt
        } else {
            opt.join(sub)
        }))
    }
}

enum Place<'a> {
    Var(&'a str),
    IVar(&'a str),
    Const(&'a str),
    Index(Value<'a>, Vec<Value<'a>>),
}

fn module_supported(m: &str) -> &'static str {
    match m {
        "OS" => "OS.mac?, OS.linux?, OS.kernel_name, OS.report",
        "Hardware::CPU" => "arm?, intel?, is_64_bit?, is_32_bit?, in_rosetta2?, avx2?, arch, type",
        "MacOS" => "MacOS.version",
        "Formula" => "Formula[\"name\"]",
        "Version" => "Version.new",
        _ => "",
    }
}

fn recv_desc(v: &Value<'_>) -> String {
    match v {
        Value::Nil => "nil".into(),
        Value::Module(m) => m.to_string(),
        other => other.type_name().to_string(),
    }
}

pub(crate) fn hash_insert<'a>(pairs: &mut Vec<(Value<'a>, Value<'a>)>, k: Value<'a>, v: Value<'a>) {
    match pairs.iter_mut().find(|(existing, _)| existing.eq_value(&k)) {
        Some(slot) => slot.1 = v,
        None => pairs.push((k, v)),
    }
}

fn merge_kw<'a>(base: Option<Value<'a>>, more: Value<'a>) -> Value<'a> {
    let Some(Value::Hash(b)) = base else {
        return more;
    };
    if let Value::Hash(m) = &more {
        for (k, v) in m.borrow().iter() {
            hash_insert(&mut b.borrow_mut(), k.clone(), v.clone());
        }
    }
    Value::Hash(b)
}

fn is_blank(v: &Value<'_>) -> bool {
    match v {
        Value::Nil | Value::Bool(false) => true,
        Value::Str(s) => s.trim().is_empty(),
        Value::Array(a) => a.borrow().is_empty(),
        Value::Hash(h) => h.borrow().is_empty(),
        _ => false,
    }
}

/// Ruby raises on a recursive array; nesting deeper than 64 counts as one.
fn flatten_into<'a>(
    items: &[Value<'a>],
    out: &mut Vec<Value<'a>>,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("tried to flatten a recursive array".into());
    }
    for i in items {
        match i {
            Value::Array(a) => flatten_into(&a.borrow(), out, depth + 1)?,
            other => out.push(other.clone()),
        }
    }
    Ok(())
}

pub(crate) fn compare_values(a: &Value<'_>, b: &Value<'_>) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
            let f = |v: &Value<'_>| match v {
                Value::Int(i) => *i as f64,
                Value::Float(f) => *f,
                _ => 0.0,
            };
            f(a).partial_cmp(&f(b))
        }
        (Value::Version(x), _) => b.as_text().map(|y| compare_versions(x, &y)),
        (_, Value::Version(y)) => a.as_text().map(|x| compare_versions(&x, y)),
        (Value::Array(x), Value::Array(y)) => {
            let (x, y) = (x.borrow(), y.borrow());
            for (p, q) in x.iter().zip(y.iter()) {
                match compare_values(p, q)? {
                    std::cmp::Ordering::Equal => {}
                    o => return Some(o),
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        _ => match (a.as_text(), b.as_text()) {
            (Some(x), Some(y)) => Some(x.cmp(&y)),
            _ => None,
        },
    }
}

fn leading_int(s: &str) -> i64 {
    let t = s.trim_start();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().map_or(0, |n| sign * n)
}

/// `a-z` ranges in `tr`/`count` character sets.
fn expand_tr(set: &str) -> Vec<char> {
    let chars: Vec<char> = set.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i + 1] == '-' {
            let (a, b) = (chars[i] as u32, chars[i + 2] as u32);
            out.extend((a..=b).filter_map(char::from_u32));
            i += 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// A regex source with no special characters, as plain text.
pub(crate) fn regex_literal(src: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = src.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(e) if e.is_ascii_punctuation() || e == ' ' => out.push(e),
                _ => return None,
            },
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' => {
                return None;
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// Text of a `sub`/`gsub`/`split` pattern: a string, or a regex without
/// special characters.
pub(crate) fn pattern_text<'a>(v: &Value<'a>, line: usize) -> Result<String, Flow<'a>> {
    match v {
        Value::Regex(r) => regex_literal(r).ok_or_else(|| {
            unsupported(
                line,
                &format!("regular expression patterns (`/{r}/`)"),
                "plain string patterns and regexes without special characters",
            )
        }),
        Value::Nil => Err(invalid(line, "a pattern argument is missing")),
        other => Ok(other.to_s()),
    }
}

/// The longest string that `*`, `ljust`/`rjust` and format widths build, so
/// that tap code cannot make ferment allocate without limit.
const MAX_STRING: usize = 64 << 20;

fn format_string<'a>(fmt: &str, values: &[Value<'a>], line: usize) -> Result<String, Flow<'a>> {
    let mut out = String::new();
    let mut it = values.iter();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut spec = String::new();
        while let Some(&d) = chars.peek() {
            if d.is_ascii_digit() || d == '-' || d == '.' || d == '0' {
                spec.push(d);
                chars.next();
            } else {
                break;
            }
        }
        let conv = chars.next().unwrap_or('%');
        if conv == '%' {
            out.push('%');
            continue;
        }
        let v = it.next().cloned().unwrap_or(Value::Nil);
        let body = match conv {
            's' => v.to_s(),
            'd' | 'i' => match v {
                Value::Int(i) => i.to_string(),
                Value::Float(f) => (f as i64).to_string(),
                other => leading_int(&other.to_s()).to_string(),
            },
            other => {
                return Err(unsupported(
                    line,
                    &format!("the format directive `%{other}`"),
                    "%s, %d, %%",
                ));
            }
        };
        let left = spec.starts_with('-');
        let zero = spec.starts_with('0');
        let width: usize = spec
            .trim_start_matches(['-', '0'])
            .split('.')
            .next()
            .unwrap_or("")
            .parse()
            .unwrap_or(0);
        if width > MAX_STRING {
            return Err(invalid(line, "a format width of more than 64 MiB"));
        }
        let len = body.chars().count();
        if len >= width {
            out.push_str(&body);
        } else if left {
            out.push_str(&body);
            out.push_str(&" ".repeat(width - len));
        } else {
            out.push_str(&(if zero { "0" } else { " " }).repeat(width - len));
            out.push_str(&body);
        }
    }
    Ok(out)
}

/// Resolve `.` and `..` in a path without touching the file system.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether a Range covers a value (Integers, Floats and Strings).
pub(crate) fn range_covers(range: &(Value<'_>, Value<'_>, bool), v: &Value<'_>) -> bool {
    use std::cmp::Ordering;
    let number = |v: &Value<'_>| match v {
        Value::Int(n) => Some(*n as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    };
    let cmp = |a: &Value<'_>, b: &Value<'_>| -> Option<Ordering> {
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
            (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
            _ => number(a)?.partial_cmp(&number(b)?),
        }
    };
    let above = match &range.0 {
        Value::Nil => true,
        lo => cmp(v, lo).is_some_and(|o| o != Ordering::Less),
    };
    let below = match &range.1 {
        Value::Nil => true,
        hi => cmp(v, hi).is_some_and(|o| {
            if range.2 {
                o == Ordering::Less
            } else {
                o != Ordering::Greater
            }
        }),
    };
    above && below
}

/// `[start, end)` element bounds of `str[range]` / `ary[range]`, with Ruby's
/// negative and endless ends; `None` when the start is out of range.
pub(crate) fn range_bounds(
    range: &(Value<'_>, Value<'_>, bool),
    len: usize,
) -> Option<(usize, usize)> {
    let len = len as i64;
    let at = |v: &Value<'_>, default: i64| match v {
        Value::Int(n) if *n < 0 => n + len,
        Value::Int(n) => *n,
        _ => default,
    };
    let start = at(&range.0, 0);
    let mut end = at(&range.1, len - 1);
    if !matches!(range.1, Value::Nil) && range.2 {
        end -= 1;
    }
    if start < 0 || start > len {
        return None;
    }
    let end = (end + 1).clamp(start, len);
    Some((start as usize, end as usize))
}

/// The result of a cask's `system_command`: an object with `stdout`,
/// `stderr`, `exit_status` and `success?`.
pub(crate) fn system_command_result<'a>(stdout: String, ok: bool) -> Value<'a> {
    let obj = Object {
        class: "SystemCommand::Result".into(),
        ivars: Default::default(),
    };
    obj.ivars
        .borrow_mut()
        .insert("@stdout".into(), Value::str(stdout));
    obj.ivars
        .borrow_mut()
        .insert("@success".into(), Value::Bool(ok));
    Value::Object(Rc::new(obj))
}

/// A rescued exception: an object with `message` and `to_s`.
pub(crate) fn exception_object<'a>(message: &str) -> Value<'a> {
    let obj = Object {
        class: "RuntimeError".into(),
        ivars: Default::default(),
    };
    obj.ivars
        .borrow_mut()
        .insert("@message".into(), Value::str(message));
    Value::Object(Rc::new(obj))
}
