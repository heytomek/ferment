//! `brew bundle` Brewfiles.

use serde_json::{Map, Value as Json};

use crate::interp::{Args, Dsl, Flow, Interp, R, invalid};
use crate::parser::parse;
use crate::value::{Scope, Value};
use crate::{Error, Host};

/// One line of a Brewfile, in file order.
///
/// `options` are JSON objects whose keys are the keyword names without a
/// colon (`"restart_service"`); symbol values keep the API encoding
/// (`":changed"`).
#[derive(Debug, Clone, PartialEq)]
pub enum BrewfileEntry {
    /// `tap "user/repo"`, optionally with a clone URL and options such as `trusted:`.
    Tap {
        name: String,
        url: Option<String>,
        options: Json,
    },
    /// `brew "name", ...`. Names are lowercased and `user/homebrew-repo/x`
    /// becomes `user/repo/x`, as in `brew bundle`.
    Brew {
        name: String,
        options: Json,
    },
    /// `cask "token", ...`. `token` is the short token; `options.full_name` is
    /// the name as written and `options.args` includes earlier `cask_args`.
    Cask {
        token: String,
        options: Json,
    },
    Mas {
        name: String,
        id: u64,
    },
    Vscode {
        id: String,
    },
    /// `go`, `cargo`, `uv`, `npm`, `krew`, `flatpak`, `winget` and other
    /// `brew bundle` extensions.
    Other {
        kind: String,
        name: String,
        options: Json,
    },
}

#[derive(Default)]
pub(crate) struct BrewfileState {
    entries: Vec<BrewfileEntry>,
    cask_args: Map<String, Json>,
}

const OTHER_KINDS: &[&str] = &[
    "go",
    "cargo",
    "uv",
    "npm",
    "krew",
    "flatpak",
    "winget",
    "whalebrew",
    "pip",
    "gem",
];

/// Evaluate a Brewfile for `host` and return its entries in order.
pub fn load_brewfile(source: &str, host: &Host) -> Result<Vec<BrewfileEntry>, Error> {
    let program = parse(source)?;
    let mut it = Interp::new(
        host,
        "Brewfile",
        Dsl::Brewfile(BrewfileState::default()),
        None,
    );
    let scope = Scope::root();
    it.eval_body(&program, &scope)
        .map_err(|f| f.into_error(0))?;
    let Dsl::Brewfile(st) = it.dsl else {
        unreachable!("Brewfile DSL")
    };
    Ok(st.entries)
}

/// Options as JSON with plain keys.
fn options_json(v: &Value<'_>) -> Json {
    match v {
        Value::Hash(h) => {
            let mut m = Map::new();
            for (k, v) in h.borrow().iter() {
                m.insert(k.to_s(), options_json(v));
            }
            Json::Object(m)
        }
        Value::Array(a) => Json::Array(a.borrow().iter().map(options_json).collect()),
        other => other.to_json(),
    }
}

fn sanitize_tap(name: &str) -> String {
    let name = name.to_lowercase();
    match name.split_once('/') {
        Some((user, repo)) if !repo.contains('/') => {
            format!("{user}/{}", repo.strip_prefix("homebrew-").unwrap_or(repo))
        }
        _ => name,
    }
}

impl<'a> Interp<'a> {
    fn bstate(&mut self) -> &mut BrewfileState {
        match &mut self.dsl {
            Dsl::Brewfile(s) => s,
            _ => unreachable!("Brewfile state outside a Brewfile"),
        }
    }

    pub(crate) fn brewfile_fn(
        &mut self,
        name: &str,
        args: &mut Args<'a>,
        line: usize,
    ) -> Option<R<'a>> {
        if !matches!(
            name,
            "tap" | "brew" | "cask" | "mas" | "vscode" | "cask_args"
        ) && !OTHER_KINDS.contains(&name)
        {
            return None;
        }
        let r: Result<(), Flow<'a>> = (|| {
            if name == "cask_args" {
                if let Json::Object(m) = args.kw.as_ref().map_or(Json::Null, options_json) {
                    self.bstate().cask_args.extend(m);
                }
                return Ok(());
            }
            let Some(first) = args.pos.first() else {
                return Err(invalid(
                    line,
                    format!("`{name}` needs a name, for example `{name} \"x\"`"),
                ));
            };
            let entry_name = self.text(first, line, &format!("the name in `{name}`"))?;
            // Options may be a positional hash, keywords, or both.
            let mut options = Map::new();
            for v in args.pos.iter().skip(1).chain(args.kw.iter()) {
                if let Json::Object(m) = options_json(v) {
                    options.extend(m);
                }
            }
            let entry = match name {
                "tap" => {
                    let url = match args.pos.get(1) {
                        Some(Value::Str(s)) => Some(s.to_string()),
                        _ => None,
                    };
                    BrewfileEntry::Tap {
                        name: sanitize_tap(&entry_name),
                        url,
                        options: Json::Object(options),
                    }
                }
                "brew" => {
                    let lower = entry_name.to_lowercase();
                    let name = match lower.rsplit_once('/') {
                        Some((tap, formula)) if tap.contains('/') => {
                            if tap == "homebrew/homebrew" || tap == "homebrew/core" {
                                formula.to_string()
                            } else {
                                format!("{}/{formula}", sanitize_tap(tap))
                            }
                        }
                        _ => lower,
                    };
                    BrewfileEntry::Brew {
                        name,
                        options: Json::Object(options),
                    }
                }
                "cask" => {
                    let token = entry_name
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry_name)
                        .to_lowercase();
                    let mut merged = self.bstate().cask_args.clone();
                    if let Some(Json::Object(own)) = options.get("args") {
                        merged.extend(own.clone());
                    }
                    options.insert("full_name".into(), Json::String(entry_name));
                    if !merged.is_empty() {
                        options.insert("args".into(), Json::Object(merged));
                    }
                    BrewfileEntry::Cask {
                        token,
                        options: Json::Object(options),
                    }
                }
                "mas" => {
                    let id = match args.kw("id") {
                        Some(Value::Int(n)) if n > 0 => n as u64,
                        _ => {
                            return Err(invalid(
                                line,
                                format!(
                                    "`mas \"{entry_name}\"` needs `id:` with the App Store number, for example `id: 497799835`"
                                ),
                            ));
                        }
                    };
                    BrewfileEntry::Mas {
                        name: entry_name,
                        id,
                    }
                }
                "vscode" => BrewfileEntry::Vscode { id: entry_name },
                kind => BrewfileEntry::Other {
                    kind: kind.to_string(),
                    name: entry_name,
                    options: Json::Object(options),
                },
            };
            self.bstate().entries.push(entry);
            Ok(())
        })();
        Some(r.map(|()| Value::Nil))
    }
}
