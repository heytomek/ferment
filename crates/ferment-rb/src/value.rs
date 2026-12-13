//! Runtime values, their Ruby string forms, equality, version ordering and
//! the JSON encoding used by Homebrew's internal API.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::path::PathBuf;
use std::rc::Rc;

use serde_json::{Map, Value as Json};

use crate::ast::{Node, Param};

pub(crate) type Shared<T> = Rc<RefCell<T>>;

#[derive(Clone)]
pub(crate) enum Value<'a> {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    Sym(Rc<str>),
    Array(Shared<Vec<Value<'a>>>),
    /// Insertion-ordered pairs; hashes in these files are tiny, so lookup is linear.
    Hash(Shared<Vec<(Value<'a>, Value<'a>)>>),
    Path(Rc<PathBuf>),
    Version(Rc<str>),
    Regex(Rc<str>),
    Proc(Rc<Closure<'a>>),
    /// A built-in module or class such as `OS`, `Hardware::CPU` or `Dir`.
    Module(&'static str),
    /// `Formula["name"]`: another formula, known only by name.
    FormulaRef(Rc<str>),
    /// The string an `inreplace` block edits.
    Inreplace(Shared<String>),
    /// `self` in a formula, cask or Brewfile body.
    SelfObj,
}

pub(crate) struct Closure<'a> {
    pub params: &'a [Param],
    pub body: &'a [Node],
    pub scope: Shared<Scope<'a>>,
    pub line: usize,
}

#[derive(Default)]
pub(crate) struct Scope<'a> {
    pub vars: Vec<(&'a str, Value<'a>)>,
    pub parent: Option<Shared<Scope<'a>>>,
}

impl<'a> Scope<'a> {
    pub(crate) fn root() -> Shared<Scope<'a>> {
        Rc::new(RefCell::new(Scope::default()))
    }

    pub(crate) fn child(parent: &Shared<Scope<'a>>) -> Shared<Scope<'a>> {
        Rc::new(RefCell::new(Scope {
            vars: Vec::new(),
            parent: Some(parent.clone()),
        }))
    }

    pub(crate) fn get(scope: &Shared<Scope<'a>>, name: &str) -> Option<Value<'a>> {
        let s = scope.borrow();
        if let Some((_, v)) = s.vars.iter().find(|(n, _)| *n == name) {
            return Some(v.clone());
        }
        s.parent.as_ref().and_then(|p| Scope::get(p, name))
    }

    /// Assign to the nearest scope that has `name`, else define it here.
    pub(crate) fn set(scope: &Shared<Scope<'a>>, name: &'a str, value: Value<'a>) {
        if !Scope::assign_existing(scope, name, &value) {
            scope.borrow_mut().vars.push((name, value));
        }
    }

    fn assign_existing(scope: &Shared<Scope<'a>>, name: &str, value: &Value<'a>) -> bool {
        let mut s = scope.borrow_mut();
        if let Some(slot) = s.vars.iter_mut().find(|(n, _)| *n == name) {
            slot.1 = value.clone();
            return true;
        }
        match s.parent.clone() {
            Some(p) => {
                drop(s);
                Scope::assign_existing(&p, name, value)
            }
            None => false,
        }
    }

    pub(crate) fn define(scope: &Shared<Scope<'a>>, name: &'a str, value: Value<'a>) {
        scope.borrow_mut().vars.push((name, value));
    }
}

impl<'a> Value<'a> {
    pub(crate) fn str(s: impl AsRef<str>) -> Self {
        Value::Str(Rc::from(s.as_ref()))
    }

    pub(crate) fn sym(s: impl AsRef<str>) -> Self {
        Value::Sym(Rc::from(s.as_ref()))
    }

    pub(crate) fn path(p: impl Into<PathBuf>) -> Self {
        Value::Path(Rc::new(p.into()))
    }

    pub(crate) fn array(items: Vec<Value<'a>>) -> Self {
        Value::Array(Rc::new(RefCell::new(items)))
    }

    pub(crate) fn hash(pairs: Vec<(Value<'a>, Value<'a>)>) -> Self {
        Value::Hash(Rc::new(RefCell::new(pairs)))
    }

    pub(crate) fn truthy(&self) -> bool {
        !matches!(self, Value::Nil | Value::Bool(false))
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Bool(_) => "Boolean",
            Value::Int(_) => "Integer",
            Value::Float(_) => "Float",
            Value::Str(_) => "String",
            Value::Sym(_) => "Symbol",
            Value::Array(_) => "Array",
            Value::Hash(_) => "Hash",
            Value::Path(_) => "Pathname",
            Value::Version(_) => "Version",
            Value::Regex(_) => "Regexp",
            Value::Proc(_) => "Proc",
            Value::Module(m) => m,
            Value::FormulaRef(_) => "Formula",
            Value::Inreplace(_) => "String",
            Value::SelfObj => "self",
        }
    }

    /// Ruby `to_s`.
    pub(crate) fn to_s(&self) -> String {
        match self {
            Value::Nil => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(f) => float_to_s(*f),
            Value::Str(s)
            | Value::Sym(s)
            | Value::Version(s)
            | Value::Regex(s)
            | Value::FormulaRef(s) => s.to_string(),
            Value::Path(p) => p.to_string_lossy().into_owned(),
            Value::Inreplace(s) => s.borrow().clone(),
            Value::Module(m) => m.to_string(),
            Value::Array(_) | Value::Hash(_) => self.inspect(),
            Value::Proc(_) => "#<Proc>".into(),
            Value::SelfObj => "main".into(),
        }
    }

    /// Ruby `inspect`.
    pub(crate) fn inspect(&self) -> String {
        match self {
            Value::Nil => "nil".into(),
            Value::Str(s) => format!("{s:?}"),
            Value::Sym(s) => format!(":{s}"),
            Value::Path(p) => format!("#<Pathname:{}>", p.display()),
            Value::Version(v) => format!("#<Version {v:?}>"),
            Value::Regex(r) => format!("/{r}/"),
            Value::Array(items) => {
                let parts: Vec<String> = items.borrow().iter().map(Value::inspect).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Hash(pairs) => {
                let parts: Vec<String> = pairs
                    .borrow()
                    .iter()
                    .map(|(k, v)| match k {
                        Value::Sym(s) => format!("{s}: {}", v.inspect()),
                        _ => format!("{} => {}", k.inspect(), v.inspect()),
                    })
                    .collect();
                if parts.is_empty() {
                    "{}".into()
                } else {
                    format!("{{{}}}", parts.join(", "))
                }
            }
            other => other.to_s(),
        }
    }

    /// The text of a string-like value (`String`, `Symbol`, `Pathname`, `Version`).
    pub(crate) fn as_text(&self) -> Option<String> {
        match self {
            Value::Str(s) | Value::Sym(s) | Value::Version(s) => Some(s.to_string()),
            Value::Path(p) => Some(p.to_string_lossy().into_owned()),
            Value::Inreplace(s) => Some(s.borrow().clone()),
            _ => None,
        }
    }

    pub(crate) fn hash_get(&self, key: &Value<'a>) -> Option<Value<'a>> {
        let Value::Hash(pairs) = self else {
            return None;
        };
        pairs
            .borrow()
            .iter()
            .find(|(k, _)| k.eq_value(key))
            .map(|(_, v)| v.clone())
    }

    /// `kw[:name]` for a keyword-argument hash.
    pub(crate) fn kw(&self, name: &str) -> Option<Value<'a>> {
        let Value::Hash(pairs) = self else {
            return None;
        };
        pairs
            .borrow()
            .iter()
            .find(|(k, _)| matches!(k, Value::Sym(s) if &**s == name))
            .map(|(_, v)| v.clone())
    }

    pub(crate) fn eq_value(&self, other: &Value<'a>) -> bool {
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => {
                (*a as f64) == *b
            }
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Sym(a), Value::Sym(b)) => a == b,
            (Value::Path(a), Value::Path(b)) => a == b,
            (Value::Version(a), Value::Version(b)) => compare_versions(a, b) == Ordering::Equal,
            (Value::Version(a), Value::Str(b)) | (Value::Str(b), Value::Version(a)) => {
                compare_versions(a, b) == Ordering::Equal
            }
            (Value::Inreplace(a), Value::Str(b)) | (Value::Str(b), Value::Inreplace(a)) => {
                *a.borrow() == **b
            }
            (Value::Regex(a), Value::Regex(b)) => a == b,
            (Value::Module(a), Value::Module(b)) => a == b,
            (Value::FormulaRef(a), Value::FormulaRef(b)) => a == b,
            (Value::Array(a), Value::Array(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.eq_value(y))
            }
            (Value::Hash(a), Value::Hash(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                a.len() == b.len()
                    && a.iter()
                        .all(|(k, v)| b.iter().any(|(k2, v2)| k.eq_value(k2) && v.eq_value(v2)))
            }
            (Value::SelfObj, Value::SelfObj) => true,
            _ => false,
        }
    }

    /// JSON in the encoding of Homebrew's internal API: symbols become
    /// `":name"`, strings that start with `:` or `\` get a leading `\`.
    pub(crate) fn to_json(&self) -> Json {
        match self {
            Value::Nil => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Int(n) => Json::from(*n),
            Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
            Value::Sym(s) => Json::String(format!(":{s}")),
            Value::Array(items) => Json::Array(items.borrow().iter().map(Value::to_json).collect()),
            Value::Hash(pairs) => {
                let mut map = Map::new();
                for (k, v) in pairs.borrow().iter() {
                    let key = match k {
                        Value::Sym(s) => format!(":{s}"),
                        other => escape_api_string(&other.to_s()),
                    };
                    map.insert(key, v.to_json());
                }
                Json::Object(map)
            }
            other => Json::String(escape_api_string(&other.to_s())),
        }
    }
}

pub(crate) fn escape_api_string(s: &str) -> String {
    if s.starts_with(':') || s.starts_with('\\') {
        format!("\\{s}")
    } else {
        s.to_string()
    }
}

pub(crate) fn float_to_s(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
        format!("{f:.1}")
    } else {
        f.to_string()
    }
}

/// Remove blank values the way `deep_compact_blank` does (nil, false, "",
/// [], {} and 0), keeping `false` and `0` when `keep_falsey` is set.
pub(crate) fn compact_blank(v: Json, keep_falsey: bool) -> Option<Json> {
    match v {
        Json::Null => None,
        Json::Bool(false) if !keep_falsey => None,
        Json::Number(n) if !keep_falsey && n.as_f64() == Some(0.0) => None,
        Json::String(s) if s.is_empty() => None,
        Json::Array(items) => {
            let items: Vec<Json> = items
                .into_iter()
                .filter_map(|i| compact_blank(i, keep_falsey))
                .collect();
            if items.is_empty() {
                None
            } else {
                Some(Json::Array(items))
            }
        }
        Json::Object(map) => {
            let map: Map<String, Json> = map
                .into_iter()
                .filter_map(|(k, v)| compact_blank(v, keep_falsey).map(|v| (k, v)))
                .collect();
            if map.is_empty() {
                None
            } else {
                Some(Json::Object(map))
            }
        }
        other => Some(other),
    }
}

/// macOS release names that Homebrew's `MacOSVersion::SYMBOLS` knows.
pub(crate) const MACOS_RELEASES: &[(&str, u32, u32)] = &[
    ("golden_gate", 27, 0),
    ("tahoe", 26, 0),
    ("sequoia", 15, 0),
    ("sonoma", 14, 0),
    ("ventura", 13, 0),
    ("monterey", 12, 0),
    ("big_sur", 11, 0),
    ("catalina", 10, 15),
    ("mojave", 10, 14),
    ("high_sierra", 10, 13),
    ("sierra", 10, 12),
    ("el_capitan", 10, 11),
];

pub(crate) fn macos_release(name: &str) -> Option<(u32, u32)> {
    MACOS_RELEASES
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, a, b)| (*a, *b))
}

/// Compare macOS versions the way `MacOSVersion` does: by major version for
/// 11 and later, by major and minor for 10.x.
pub(crate) fn compare_macos(a: (u32, u32), b: (u32, u32)) -> Ordering {
    if a.0 >= 11 && b.0 >= 11 {
        a.0.cmp(&b.0)
    } else {
        a.cmp(&b)
    }
}

#[derive(Debug, PartialEq)]
enum VersionToken<'s> {
    Num(u64),
    Pre(u8, &'s str),
    Post(&'s str),
    Text(&'s str),
}

fn version_tokens(v: &str) -> Vec<VersionToken<'_>> {
    let mut out = Vec::new();
    let b = v.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if b[i].is_ascii_digit() {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            out.push(VersionToken::Num(v[start..i].parse().unwrap_or(u64::MAX)));
        } else if b[i].is_ascii_alphabetic() {
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &v[start..i];
            let lower = word.to_ascii_lowercase();
            let tok = match lower.as_str() {
                "alpha" | "a" => VersionToken::Pre(0, word),
                "beta" | "b" => VersionToken::Pre(1, word),
                "pre" => VersionToken::Pre(2, word),
                "rc" => VersionToken::Pre(3, word),
                "p" | "patch" | "post" => VersionToken::Post(word),
                _ => VersionToken::Text(word),
            };
            out.push(tok);
        } else {
            i += 1;
        }
    }
    out
}

/// Version ordering modelled on Homebrew's `Version#<=>`: numbers compare
/// numerically, missing parts equal zero, pre-releases (`alpha`, `beta`, `rc`)
/// sort before the release and post-releases (`p1`) after it.
pub(crate) fn compare_versions(a: &str, b: &str) -> Ordering {
    let (ta, tb) = (version_tokens(a), version_tokens(b));
    let n = ta.len().max(tb.len());
    for i in 0..n {
        let ord = match (ta.get(i), tb.get(i)) {
            (Some(x), Some(y)) => compare_tokens(x, y),
            (Some(x), None) => compare_null(x).reverse(),
            (None, Some(y)) => compare_null(y),
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Order of a missing token relative to `t`.
fn compare_null(t: &VersionToken<'_>) -> Ordering {
    match t {
        VersionToken::Num(0) => Ordering::Equal,
        VersionToken::Num(_) | VersionToken::Post(_) | VersionToken::Text(_) => Ordering::Less,
        VersionToken::Pre(..) => Ordering::Greater,
    }
}

fn compare_tokens(x: &VersionToken<'_>, y: &VersionToken<'_>) -> Ordering {
    use VersionToken::*;
    match (x, y) {
        (Num(a), Num(b)) => a.cmp(b),
        (Pre(a, sa), Pre(b, sb)) => a.cmp(b).then_with(|| sa.cmp(sb)),
        (Num(_), _) => Ordering::Greater,
        (_, Num(_)) => Ordering::Less,
        (Pre(..), _) => Ordering::Less,
        (_, Pre(..)) => Ordering::Greater,
        (Post(a) | Text(a), Post(b) | Text(b)) => a.cmp(b),
    }
}

/// Guess a version from a download URL like Homebrew's version detection
/// does for the common layouts: GitHub release tags (`/download/v1.2.3/`)
/// and `name-1.2.3.tar.gz` / `name_v1.2.3_os.zip` file names.
pub(crate) fn version_from_url(url: &str) -> Option<String> {
    let numeric = |s: &str| -> Option<String> {
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let end = s
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_digit() || *c == '.'))
            .map_or(s.len(), |(i, _)| i);
        let v = s[..end].trim_end_matches('.');
        (v.contains('.') && v.starts_with(|c: char| c.is_ascii_digit())).then(|| v.to_string())
    };
    if let Some(i) = url.find("/releases/download/") {
        let tag = url[i + "/releases/download/".len()..]
            .split('/')
            .next()
            .unwrap_or("");
        if let Some(v) = numeric(tag) {
            return Some(v);
        }
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = [
        ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tgz", ".zip", ".dmg", ".pkg", ".gz", ".xz",
        ".bz2", ".tar",
    ]
    .iter()
    .find_map(|ext| file.strip_suffix(ext))
    .unwrap_or(file);
    for part in stem.split(['-', '_']).skip(1) {
        if let Some(v) = numeric(part) {
            return Some(v);
        }
    }
    // Last resort: any `/v1.2.3/` style directory in the path.
    path.split('/').rev().skip(1).find_map(numeric)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ordering() {
        assert_eq!(compare_versions("0.6.0", "0.13.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0rc1", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0p1"), Ordering::Less);
        assert_eq!(compare_versions("2.10", "2.9"), Ordering::Greater);
    }

    #[test]
    fn url_versions() {
        let u = "https://github.com/crmne/tonepush/releases/download/v0.13.0/tonepush-v0.13.0-macos-universal.tar.gz";
        assert_eq!(version_from_url(u).as_deref(), Some("0.13.0"));
        assert_eq!(
            version_from_url("https://x.org/wget-1.25.0.tar.gz").as_deref(),
            Some("1.25.0")
        );
        assert_eq!(
            version_from_url(
                "https://releases.hashicorp.com/vault/2.2.2/vault_2.2.2_darwin_arm64.zip"
            )
            .as_deref(),
            Some("2.2.2")
        );
    }
}
