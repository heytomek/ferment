//! Ruby regular expressions on the `regex` crate: translation of Ruby
//! (Onigmo) syntax, `MatchData`, and Ruby replacement strings.

use std::rc::Rc;

/// A successful match, as Ruby's `MatchData` shows it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MatchInfo {
    /// Group 0 (the whole match), then each capture group.
    pub groups: Vec<Option<String>>,
    /// Named groups and their indexes.
    pub names: Vec<(String, usize)>,
    pub pre: String,
    pub post: String,
    /// Character offset of the match in the subject.
    pub begin: usize,
}

impl MatchInfo {
    pub(crate) fn new(re: &regex::Regex, caps: &regex::Captures<'_>, subject: &str) -> MatchInfo {
        let whole = caps.get(0).expect("group 0");
        MatchInfo {
            groups: (0..caps.len())
                .map(|i| caps.get(i).map(|m| m.as_str().to_owned()))
                .collect(),
            names: re
                .capture_names()
                .enumerate()
                .filter_map(|(i, name)| name.map(|n| (n.to_owned(), i)))
                .collect(),
            pre: subject[..whole.start()].to_owned(),
            post: subject[whole.end()..].to_owned(),
            begin: subject[..whole.start()].chars().count(),
        }
    }

    pub(crate) fn named(&self, name: &str) -> Option<Option<&str>> {
        self.names
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, i)| self.groups.get(*i).and_then(|g| g.as_deref()))
    }
}

/// Translate a Ruby regular expression source to `regex` syntax. Ruby's `^`
/// and `$` always match at line ends, its `m` flag is dot-all, `\h` is a hex
/// digit, `\Z` allows one final newline. Lookaround, atomic groups and
/// backreferences have no `regex` equivalent and are refused.
pub(crate) fn translate(src: &str) -> Result<String, String> {
    let mut out = String::from("(?m)");
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut in_class = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let Some(&next) = chars.get(i + 1) else {
                    return Err("a regular expression ends with a backslash".into());
                };
                i += 2;
                match next {
                    'h' => out.push_str(if in_class > 0 {
                        "0-9a-fA-F"
                    } else {
                        "[0-9a-fA-F]"
                    }),
                    'H' => out.push_str("[^0-9a-fA-F]"),
                    'Z' => out.push_str(r"\n?\z"),
                    'A' | 'z' | 'b' | 'B' | 'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'n' | 't' | 'r'
                    | 'f' | 'v' | 'x' | 'u' | 'p' | 'P' => {
                        out.push('\\');
                        out.push(next);
                    }
                    'e' => out.push_str(r"\x1b"),
                    'G' => return Err("`\\G` anchors".into()),
                    'k' | '1'..='9' => return Err("backreferences (`\\1`, `\\k<name>`)".into()),
                    'K' => return Err("`\\K`".into()),
                    other if other.is_ascii_alphanumeric() => {
                        return Err(format!("the escape `\\{other}`"));
                    }
                    // Escaped punctuation is literal. `regex` accepts an escape
                    // before any ASCII punctuation except `<` and `>`.
                    '<' | '>' => out.push(next),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                continue;
            }
            '[' => {
                // POSIX classes `[[:alpha:]]` pass through.
                if in_class > 0 && chars.get(i + 1) == Some(&':') {
                    let end = chars[i..].iter().position(|&c| c == ']').map(|p| p + i);
                    if let Some(end) = end {
                        out.extend(&chars[i..=end]);
                        i = end + 1;
                        continue;
                    }
                }
                in_class += 1;
                out.push('[');
                // `[]...]` and `[^]...]`: a leading `]` is literal.
                if chars.get(i + 1) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                if chars.get(i + 1) == Some(&']') {
                    out.push_str(r"\]");
                    i += 1;
                }
            }
            ']' if in_class > 0 => {
                in_class -= 1;
                out.push(']');
            }
            ']' => out.push_str(r"\]"),
            '&' | '~' | '-' if in_class > 0 && chars.get(i + 1) == Some(&c) => {
                // `regex` reads `&&`, `~~` and `--` in classes as set operations.
                out.push('\\');
                out.push(c);
            }
            '(' if in_class == 0 && chars.get(i + 1) == Some(&'?') => {
                let rest: String = chars[i + 2..].iter().take(3).collect();
                if rest.starts_with('=')
                    || rest.starts_with('!')
                    || rest.starts_with("<=")
                    || rest.starts_with("<!")
                {
                    return Err("lookahead and lookbehind (`(?=`, `(?!`, `(?<=`, `(?<!`)".into());
                }
                if rest.starts_with('>') {
                    return Err("atomic groups (`(?>`)".into());
                }
                if rest.starts_with('#') {
                    // A comment group: skip it.
                    let end = chars[i..]
                        .iter()
                        .position(|&c| c == ')')
                        .map_or(chars.len(), |p| p + i + 1);
                    i = end;
                    continue;
                }
                if rest.starts_with('<') || rest.starts_with('\'') || rest.starts_with(':') {
                    // Named group `(?<n>` / `(?'n'` or non-capturing `(?:`.
                    if rest.starts_with('\'') {
                        let end = chars[i + 3..]
                            .iter()
                            .position(|&c| c == '\'')
                            .map(|p| p + i + 3);
                        let Some(end) = end else {
                            return Err("an unterminated group name".into());
                        };
                        out.push_str("(?<");
                        out.extend(&chars[i + 3..end]);
                        out.push('>');
                        i = end + 1;
                        continue;
                    }
                    out.push_str("(?");
                    i += 2;
                    continue;
                }
                // Inline flags `(?imx-imx)` or `(?imx-imx:...)`: Ruby's m is dot-all.
                let mut j = i + 2;
                let mut flags = String::new();
                while let Some(&f) = chars.get(j) {
                    match f {
                        'm' => flags.push('s'),
                        'i' | 'x' | '-' => flags.push(f),
                        _ => break,
                    }
                    j += 1;
                }
                match chars.get(j) {
                    Some(':' | ')') if !flags.is_empty() => {
                        out.push_str("(?");
                        out.push_str(&flags);
                        out.push(chars[j]);
                        i = j + 1;
                        continue;
                    }
                    _ => {
                        return Err(format!(
                            "the group syntax `(?{}`",
                            chars.get(i + 2).copied().unwrap_or(' ')
                        ));
                    }
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    Ok(out)
}

/// Compile a Ruby regular expression source.
pub(crate) fn compile(src: &str) -> Result<Rc<regex::Regex>, String> {
    let translated = translate(src)?;
    regex::Regex::new(&translated)
        .map(Rc::new)
        .map_err(|e| format!("the regular expression /{src}/ ({e})"))
}

/// Expand a Ruby replacement string (`\0`, `\&`, `\1`..`\9`, `\k<name>`,
/// `\\`) for one match.
pub(crate) fn expand(rep: &str, caps: &regex::Captures<'_>) -> String {
    let mut out = String::new();
    let mut chars = rep.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('0' | '&') => out.push_str(caps.get(0).map_or("", |m| m.as_str())),
            Some(d @ '1'..='9') => {
                let n = d.to_digit(10).expect("digit") as usize;
                out.push_str(caps.get(n).map_or("", |m| m.as_str()));
            }
            Some('k') if chars.peek() == Some(&'<') => {
                chars.next();
                let name: String = chars.by_ref().take_while(|&c| c != '>').collect();
                out.push_str(caps.name(&name).map_or("", |m| m.as_str()));
            }
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

use crate::ErrorKind;
use crate::interp::{Args, Flow, Interp, R, fail, invalid, unsupported};
use crate::value::Value;

impl<'a> Interp<'a> {
    /// The compiled form of a Ruby regex source, cached per interpreter.
    pub(crate) fn regex(&mut self, src: &str, line: usize) -> Result<Rc<regex::Regex>, Flow<'a>> {
        if let Some(re) = self.regex_cache.get(src) {
            return Ok(re.clone());
        }
        let re = compile(src).map_err(|what| {
            unsupported(
                line,
                &what,
                "Ruby regular expressions without lookaround, atomic groups or backreferences",
            )
        })?;
        self.regex_cache.insert(src.to_owned(), re.clone());
        Ok(re)
    }

    /// Set `$~` and `$1`..`$9` after a match attempt.
    pub(crate) fn set_last_match(&mut self, info: Option<MatchInfo>) {
        for n in 1..=9 {
            let value = info
                .as_ref()
                .and_then(|m| m.groups.get(n).cloned().flatten())
                .map_or(Value::Nil, Value::str);
            self.ivars.insert(format!("${n}"), value);
        }
        let last = info.map_or(Value::Nil, |m| Value::Match(Rc::new(m)));
        self.ivars.insert("$~".into(), last);
    }

    /// Match `subject` against `src`; sets `$~`.
    fn match_at(
        &mut self,
        src: &str,
        subject: &str,
        line: usize,
    ) -> Result<Option<MatchInfo>, Flow<'a>> {
        let re = self.regex(src, line)?;
        let info = re
            .captures(subject)
            .map(|caps| MatchInfo::new(&re, &caps, subject));
        self.set_last_match(info.clone());
        Ok(info)
    }

    /// `String` methods whose first argument is a `Regexp`.
    pub(crate) fn string_regex_method(
        &mut self,
        recv: &Value<'a>,
        src: &str,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let s = recv.to_s();
        Ok(match name {
            "match?" => Value::Bool(self.regex(src, line)?.is_match(&s)),
            "=~" => match self.match_at(src, &s, line)? {
                Some(m) => Value::Int(m.begin as i64),
                None => Value::Nil,
            },
            "match" => match self.match_at(src, &s, line)? {
                Some(m) => {
                    let value = Value::Match(Rc::new(m));
                    match args.block {
                        Some(block) => self.yield_block(&block, vec![value], line)?,
                        None => value,
                    }
                }
                None => Value::Nil,
            },
            "start_with?" => {
                let re = self.regex(src, line)?;
                Value::Bool(re.find(&s).is_some_and(|m| m.start() == 0))
            }
            "index" => match self.regex(src, line)?.find(&s) {
                Some(m) => Value::Int(s[..m.start()].chars().count() as i64),
                None => Value::Nil,
            },
            "[]" | "slice" => {
                let Some(m) = self.match_at(src, &s, line)? else {
                    return Ok(Value::Nil);
                };
                let group = match args.pos.get(1) {
                    None => m.groups[0].clone(),
                    Some(Value::Int(n)) => m.groups.get(*n as usize).cloned().flatten(),
                    Some(other) => m.named(&other.to_s()).flatten().map(str::to_owned),
                };
                group.map_or(Value::Nil, Value::str)
            }
            "scan" => {
                let re = self.regex(src, line)?;
                let mut found = Vec::new();
                for caps in re.captures_iter(&s) {
                    let item = if caps.len() == 1 {
                        Value::str(&caps[0])
                    } else {
                        Value::array(
                            (1..caps.len())
                                .map(|i| caps.get(i).map_or(Value::Nil, |m| Value::str(m.as_str())))
                                .collect(),
                        )
                    };
                    found.push(item);
                }
                match args.block {
                    Some(block) => {
                        for item in found {
                            self.yield_block(&block, vec![item], line)?;
                        }
                        recv.clone()
                    }
                    None => Value::array(found),
                }
            }
            "split" => {
                let re = self.regex(src, line)?;
                let limit = match args.pos.get(1) {
                    Some(Value::Int(n)) if *n > 0 => *n as usize,
                    _ => 0,
                };
                let mut parts: Vec<Value<'a>> = if limit > 0 {
                    re.splitn(&s, limit).map(Value::str).collect()
                } else {
                    re.split(&s).map(Value::str).collect()
                };
                if limit == 0 {
                    while parts.last().is_some_and(|p| p.to_s().is_empty()) {
                        parts.pop();
                    }
                }
                Value::array(parts)
            }
            "sub" | "gsub" | "sub!" | "gsub!" => {
                let re = self.regex(src, line)?;
                let global = name.starts_with('g');
                // `gsub(/re/, "a" => "b")` passes the hash as keywords.
                let replacement = args.pos.get(1).cloned().or_else(|| args.kw.clone());
                let mut out = String::with_capacity(s.len());
                let mut last = 0;
                let mut changed = false;
                for caps in re.captures_iter(&s) {
                    let whole = caps.get(0).expect("group 0");
                    out.push_str(&s[last..whole.start()]);
                    let piece = match (&replacement, &args.block) {
                        (Some(Value::Hash(map)), _) => {
                            let key = Value::str(whole.as_str());
                            map.borrow()
                                .iter()
                                .find(|(k, _)| k.eq_value(&key))
                                .map(|(_, v)| v.to_s())
                                .unwrap_or_default()
                        }
                        (Some(rep), _) => expand(&rep.to_s(), &caps),
                        (None, Some(block)) => {
                            self.set_last_match(Some(MatchInfo::new(&re, &caps, &s)));
                            self.yield_block(block, vec![Value::str(whole.as_str())], line)?
                                .to_s()
                        }
                        (None, None) => {
                            return Err(invalid(
                                line,
                                format!("`String#{name}` needs a replacement or a block"),
                            ));
                        }
                    };
                    out.push_str(&piece);
                    last = whole.end();
                    changed = true;
                    if !global {
                        break;
                    }
                }
                out.push_str(&s[last..]);
                if name.ends_with('!') {
                    if let Value::Inreplace(buf) = recv {
                        if !changed {
                            return Err(fail(
                                ErrorKind::Invalid,
                                line,
                                format!(
                                    "inreplace failed: /{src}/ did not match the file. The formula does not match the downloaded source"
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
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`String#{name}` with a regular expression"),
                    "match, match?, =~, sub, gsub, scan, split, [], slice, index, start_with?",
                ));
            }
        })
    }

    /// Methods of a `Regexp`.
    pub(crate) fn regexp_method(
        &mut self,
        src: &str,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let subject = args.pos.first().map(Value::to_s);
        Ok(match (name, subject) {
            ("source" | "to_s", _) => Value::str(src),
            ("match?", Some(s)) => Value::Bool(self.regex(src, line)?.is_match(&s)),
            ("match", Some(s)) => self
                .match_at(src, &s, line)?
                .map_or(Value::Nil, |m| Value::Match(Rc::new(m))),
            ("=~", Some(s)) => self
                .match_at(src, &s, line)?
                .map_or(Value::Nil, |m| Value::Int(m.begin as i64)),
            ("===", Some(s)) => Value::Bool(self.match_at(src, &s, line)?.is_some()),
            ("==" | "eql?", _) => Value::Bool(
                matches!(args.pos.first(), Some(Value::Regex(other)) if &**other == src),
            ),
            (_, None) if matches!(name, "match?" | "match" | "=~" | "===") => {
                self.set_last_match(None);
                if name == "match?" || name == "===" {
                    Value::Bool(false)
                } else {
                    Value::Nil
                }
            }
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`Regexp#{name}`"),
                    "source, match, match?, =~, ===",
                ));
            }
        })
    }

    /// Methods of a `MatchData`.
    pub(crate) fn match_method(
        &mut self,
        m: &MatchInfo,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let group = |v: Option<&str>| v.map_or(Value::Nil, Value::str);
        Ok(match name {
            "[]" => match args.pos.first() {
                Some(Value::Int(n)) => {
                    let n = if *n < 0 {
                        m.groups.len() as i64 + n
                    } else {
                        *n
                    };
                    group(m.groups.get(n.max(0) as usize).and_then(|g| g.as_deref()))
                }
                Some(Value::Str(n) | Value::Sym(n)) => match m.named(n) {
                    Some(g) => group(g),
                    None => {
                        return Err(invalid(
                            line,
                            format!("undefined group name reference: {n}"),
                        ));
                    }
                },
                _ => return Err(invalid(line, "`MatchData#[]` takes a group number or name")),
            },
            "to_s" => group(m.groups[0].as_deref()),
            "captures" => Value::array(m.groups[1..].iter().map(|g| group(g.as_deref())).collect()),
            "to_a" => Value::array(m.groups.iter().map(|g| group(g.as_deref())).collect()),
            "named_captures" => Value::hash(
                m.names
                    .iter()
                    .map(|(n, i)| {
                        (
                            Value::str(n),
                            group(m.groups.get(*i).and_then(|g| g.as_deref())),
                        )
                    })
                    .collect(),
            ),
            "names" => Value::array(m.names.iter().map(|(n, _)| Value::str(n)).collect()),
            "pre_match" => Value::str(&m.pre),
            "post_match" => Value::str(&m.post),
            "begin" => Value::Int(m.begin as i64),
            "size" | "length" => Value::Int(m.groups.len() as i64),
            "nil?" => Value::Bool(false),
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`MatchData#{name}`"),
                    "[], to_s, captures, to_a, named_captures, names, pre_match, post_match, begin, size",
                ));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_ruby_syntax() {
        let re = compile(r"(\w+)AT(\d)(\d)").unwrap();
        let caps = re.captures("XdebugAT56").unwrap();
        assert_eq!(&caps[1], "Xdebug");
        assert_eq!(&caps[3], "6");
        assert!(compile(r"^v?\h+\Z").unwrap().is_match("v1af\n"));
        assert!(compile(r"(?i)abc").unwrap().is_match("ABC"));
        assert!(
            compile(r"(?m)a.b").unwrap().is_match("a\nb"),
            "Ruby m is dot-all"
        );
        assert!(
            compile(r"^b$").unwrap().is_match("a\nb\nc"),
            "Ruby anchors are line anchors"
        );
        assert!(compile(r"a\/b").unwrap().is_match("a/b"));
        assert!(compile(r"[[:alpha:]]+").unwrap().is_match("abc"));
        assert!(
            compile(r"(?<major>\d+)\.(?<minor>\d+)")
                .unwrap()
                .is_match("1.2")
        );
        assert!(compile(r"foo(?=bar)").is_err());
        assert!(compile(r"(a)\1").is_err());
    }

    #[test]
    fn expands_replacements() {
        let re = compile(r"(\d+)\.(?<minor>\d+)").unwrap();
        let caps = re.captures("v1.2").unwrap();
        assert_eq!(expand(r"\1-\k<minor>-\0-\\", &caps), r"1-2-1.2-\");
    }
}
