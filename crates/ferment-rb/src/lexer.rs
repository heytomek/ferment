//! Hand-written lexer for the Ruby subset.
//!
//! Ruby's grammar depends on spacing (`foo -1` is a call, `foo - 1` is a
//! subtraction), so every token records whether whitespace came before it.
//! Heredoc bodies are read when the lexer reaches the end of the line that
//! opened them, and the already-emitted heredoc token is filled in then.

use crate::{Error, ErrorKind};

/// A piece of a string literal: literal text or the source of an `#{...}`
/// interpolation (with the line it starts on).
/// Put a regex literal's `i`, `m` and `x` flags in front of its source as
/// an inline group, which Ruby reads the same way.
fn regex_parts(mut parts: Vec<StrPart>, flags: String) -> Vec<StrPart> {
    if !flags.is_empty() {
        parts.insert(0, StrPart::Lit(format!("(?{flags})")));
    }
    parts
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StrPart {
    Lit(String),
    Code(String, usize),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Ident(String),
    Const(String),
    IVar(String),
    GVar(String),
    /// `name:` in a hash or keyword argument.
    Label(String),
    /// `"name":` in a hash.
    StrLabel(Vec<StrPart>),
    Int(i64),
    Float(f64),
    Str(Vec<StrPart>),
    /// A backtick or `%x(...)` command string.
    XStr(Vec<StrPart>),
    Sym(String),
    DSym(Vec<StrPart>),
    Regex(Vec<StrPart>),
    Words(Vec<String>),
    /// `%W[...]`: words with `#{...}` interpolation.
    DWords(Vec<Vec<StrPart>>),
    Symbols(Vec<String>),
    Kw(&'static str),
    Op(&'static str),
    Nl,
    Eof,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub tok: Tok,
    pub line: usize,
    /// Whitespace (or a line start) came directly before this token.
    pub spaced: bool,
}

const KEYWORDS: &[&str] = &[
    "alias",
    "and",
    "begin",
    "break",
    "case",
    "class",
    "def",
    "do",
    "else",
    "elsif",
    "end",
    "ensure",
    "false",
    "for",
    "if",
    "in",
    "module",
    "next",
    "nil",
    "not",
    "or",
    "redo",
    "rescue",
    "retry",
    "return",
    "self",
    "super",
    "then",
    "true",
    "undef",
    "unless",
    "until",
    "when",
    "while",
    "yield",
    "__FILE__",
    "__LINE__",
    "__dir__",
    "__method__",
];

/// Operators, longest first so that prefix matching picks the longest one.
const OPS: &[&str] = &[
    "**=", "<=>", "===", "...", "<<=", ">>=", "&&=", "||=", "**", "==", "!=", ">=", "<=", "&&",
    "||", "<<", ">>", "+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "=~", "!~", "..", "::", "=>",
    "->", "&.", "+", "-", "*", "/", "%", "=", "<", ">", "!", "&", "|", "^", "~", "?", ":", ",",
    ".", ";", "(", ")", "[", "]", "{", "}",
];

/// After these operators a newline does not end the statement.
const CONTINUATION_OPS: &[&str] = &[
    "**=", "<=>", "===", "<<=", ">>=", "&&=", "||=", "**", "==", "!=", ">=", "<=", "&&", "||",
    "<<", ">>", "+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "=~", "!~", "::", "=>", "->", "&.",
    "+", "-", "*", "/", "%", "=", "<", ">", "!", "&", "^", "~", "?", ":", ",", ".", "(", "[", "{",
];

struct Heredoc {
    token: usize,
    id: String,
    indented_end: bool,
    squiggly: bool,
    interpolate: bool,
}

struct Lexer<'s> {
    src: &'s str,
    b: &'s [u8],
    pos: usize,
    line: usize,
    toks: Vec<Token>,
    heredocs: Vec<Heredoc>,
}

fn syntax(line: usize, message: String) -> Error {
    Error::new(ErrorKind::Syntax, line, message)
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

pub(crate) fn lex(src: &str, first_line: usize) -> Result<Vec<Token>, Error> {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        pos: 0,
        line: first_line,
        toks: Vec::new(),
        heredocs: Vec::new(),
    };
    lx.run()?;
    Ok(lx.toks)
}

impl<'s> Lexer<'s> {
    fn peek(&self, off: usize) -> u8 {
        self.b.get(self.pos + off).copied().unwrap_or(0)
    }

    fn push(&mut self, tok: Tok, line: usize, spaced: bool) {
        self.toks.push(Token { tok, line, spaced });
    }

    /// The previous token ends a value, so `/`, `%`, `<<` and `[` after it are
    /// operators rather than literal starts.
    fn prev_is_value(&self) -> bool {
        match self.toks.last().map(|t| &t.tok) {
            Some(
                Tok::Ident(_)
                | Tok::Const(_)
                | Tok::IVar(_)
                | Tok::GVar(_)
                | Tok::Int(_)
                | Tok::Float(_)
                | Tok::Str(_)
                | Tok::XStr(_)
                | Tok::Sym(_)
                | Tok::DSym(_)
                | Tok::Regex(_)
                | Tok::Words(_)
                | Tok::DWords(_)
                | Tok::Symbols(_),
            ) => true,
            Some(Tok::Op(op)) => matches!(*op, ")" | "]" | "}"),
            Some(Tok::Kw(kw)) => matches!(*kw, "end" | "self" | "true" | "false" | "nil"),
            _ => false,
        }
    }

    /// The previous token is a bare identifier that may be a command call
    /// taking this literal as its first argument (`regex /x/`, `foo %w[a]`).
    fn prev_is_command(&self, spaced: bool) -> bool {
        let is_ident = matches!(self.toks.last().map(|t| &t.tok), Some(Tok::Ident(_)));
        spaced && is_ident && !matches!(self.peek(1), b' ' | b'\t' | b'=' | b'\n')
    }

    fn run(&mut self) -> Result<(), Error> {
        let mut spaced = true;
        loop {
            let c = self.peek(0);
            match c {
                0 => break,
                b' ' | b'\t' | b'\r' => {
                    self.pos += 1;
                    spaced = true;
                }
                b'\\' if self.peek(1) == b'\n' => {
                    self.pos += 2;
                    self.line += 1;
                    spaced = true;
                }
                b'\\' if self.peek(1) == b'\r' && self.peek(2) == b'\n' => {
                    self.pos += 3;
                    self.line += 1;
                    spaced = true;
                }
                b'#' => {
                    while self.peek(0) != b'\n' && self.peek(0) != 0 {
                        self.pos += 1;
                    }
                }
                b'\n' => {
                    let line = self.line;
                    self.pos += 1;
                    self.line += 1;
                    self.read_heredoc_bodies()?;
                    self.newline(line);
                    spaced = true;
                    // `=begin` ... `=end` block comments and `__END__` start at column 0.
                    loop {
                        if self.b[self.pos..].starts_with(b"=begin") && !is_ident_char(self.peek(6))
                        {
                            self.skip_block_comment()?;
                        } else if self.b[self.pos..].starts_with(b"__END__")
                            && matches!(self.peek(7), b'\n' | b'\r' | 0)
                        {
                            self.pos = self.b.len();
                            break;
                        } else {
                            break;
                        }
                    }
                }
                _ => {
                    if self.pos == 0 && self.b.starts_with(b"=begin") {
                        self.skip_block_comment()?;
                        continue;
                    }
                    self.token(spaced)?;
                    spaced = false;
                }
            }
        }
        if let Some(h) = self.heredocs.first() {
            return Err(syntax(
                self.toks[h.token].line,
                format!(
                    "the heredoc `{}` has no terminator line. Add a line `{}` after its body",
                    h.id, h.id
                ),
            ));
        }
        let line = self.line;
        self.newline(line);
        self.push(Tok::Eof, line, true);
        Ok(())
    }

    fn skip_block_comment(&mut self) -> Result<(), Error> {
        let start = self.line;
        loop {
            // Skip the current line.
            while self.peek(0) != b'\n' {
                if self.peek(0) == 0 {
                    return Err(syntax(
                        start,
                        "`=begin` comment has no `=end` line. Add `=end` at the start of a line"
                            .into(),
                    ));
                }
                self.pos += 1;
            }
            self.pos += 1;
            self.line += 1;
            if self.b[self.pos..].starts_with(b"=end") && !is_ident_char(self.peek(4)) {
                while self.peek(0) != b'\n' && self.peek(0) != 0 {
                    self.pos += 1;
                }
                return Ok(());
            }
        }
    }

    /// Emit a newline token unless the statement obviously continues.
    fn newline(&mut self, line: usize) {
        let continues = match self.toks.last().map(|t| &t.tok) {
            None | Some(Tok::Nl) => true,
            Some(Tok::Op(op)) => CONTINUATION_OPS.contains(op),
            Some(Tok::Kw(kw)) => matches!(*kw, "and" | "or" | "not"),
            Some(Tok::Label(_) | Tok::StrLabel(_)) => true,
            _ => false,
        };
        if continues || self.next_line_starts_with_dot() {
            return;
        }
        self.push(Tok::Nl, line, true);
    }

    /// Leading-dot method chains continue the previous line.
    fn next_line_starts_with_dot(&self) -> bool {
        let mut i = self.pos;
        loop {
            while i < self.b.len() && matches!(self.b[i], b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            if i < self.b.len() && self.b[i] == b'#' {
                while i < self.b.len() && self.b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            break;
        }
        let at = |k: usize| self.b.get(k).copied().unwrap_or(0);
        (at(i) == b'.' && at(i + 1) != b'.') || (at(i) == b'&' && at(i + 1) == b'.')
    }

    fn read_heredoc_bodies(&mut self) -> Result<(), Error> {
        let pending = std::mem::take(&mut self.heredocs);
        for h in pending {
            let start_line = self.line;
            let mut lines: Vec<&str> = Vec::new();
            loop {
                if self.pos >= self.b.len() {
                    return Err(syntax(
                        self.toks[h.token].line,
                        format!(
                            "the heredoc `{}` has no terminator line. Add a line `{}` after its body",
                            h.id, h.id
                        ),
                    ));
                }
                let end = self.b[self.pos..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(self.b.len(), |k| self.pos + k);
                let raw = &self.src[self.pos..end];
                self.pos = (end + 1).min(self.b.len());
                self.line += 1;
                let text = raw.strip_suffix('\r').unwrap_or(raw);
                let candidate = if h.indented_end {
                    text.trim_start()
                } else {
                    text
                };
                if candidate == h.id {
                    break;
                }
                lines.push(raw);
            }
            let mut body = String::new();
            if h.squiggly {
                let indent = lines
                    .iter()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
                    .min()
                    .unwrap_or(0);
                for l in &lines {
                    let strip = (l.len() - l.trim_start_matches([' ', '\t']).len()).min(indent);
                    body.push_str(&l[strip..]);
                    body.push('\n');
                }
            } else {
                for l in &lines {
                    body.push_str(l);
                    body.push('\n');
                }
            }
            let parts = if h.interpolate {
                parse_dq(&body, start_line, false)?
            } else {
                vec![StrPart::Lit(body)]
            };
            self.toks[h.token].tok = Tok::Str(parts);
        }
        Ok(())
    }

    fn token(&mut self, spaced: bool) -> Result<(), Error> {
        let line = self.line;
        let c = self.peek(0);
        let after_dot = matches!(
            self.toks.last().map(|t| &t.tok),
            Some(Tok::Op(".") | Tok::Op("&."))
        );

        if c.is_ascii_digit() {
            return self.number(spaced);
        }
        if is_ident_start(c) {
            let start = self.pos;
            while is_ident_char(self.peek(0)) {
                self.pos += 1;
            }
            // `name?` and `name!` method names, but not `a != b`.
            if matches!(self.peek(0), b'?' | b'!') && self.peek(1) != b'=' {
                self.pos += 1;
            }
            let word = &self.src[start..self.pos];
            // Labels (`key:`) but not `A::B`.
            let plain =
                word.as_bytes()[word.len() - 1] != b'?' && word.as_bytes()[word.len() - 1] != b'!';
            if plain && self.peek(0) == b':' && self.peek(1) != b':' && !after_dot {
                self.pos += 1;
                self.push(Tok::Label(word.to_string()), line, spaced);
                return Ok(());
            }
            if !after_dot {
                if let Some(kw) = KEYWORDS.iter().find(|k| **k == word) {
                    self.push(Tok::Kw(kw), line, spaced);
                    return Ok(());
                }
                if word == "defined?" {
                    self.push(Tok::Kw("defined?"), line, spaced);
                    return Ok(());
                }
            }
            let tok = if word.as_bytes()[0].is_ascii_uppercase() {
                Tok::Const(word.to_string())
            } else {
                Tok::Ident(word.to_string())
            };
            self.push(tok, line, spaced);
            return Ok(());
        }
        match c {
            b'@' => {
                let start = self.pos;
                self.pos += 1;
                if self.peek(0) == b'@' {
                    self.pos += 1;
                }
                while is_ident_char(self.peek(0)) {
                    self.pos += 1;
                }
                self.push(
                    Tok::IVar(self.src[start..self.pos].to_string()),
                    line,
                    spaced,
                );
            }
            b'$' => {
                let start = self.pos;
                self.pos += 1;
                if is_ident_char(self.peek(0)) {
                    while is_ident_char(self.peek(0)) {
                        self.pos += 1;
                    }
                } else {
                    self.pos += 1;
                }
                self.push(
                    Tok::GVar(self.src[start..self.pos].to_string()),
                    line,
                    spaced,
                );
            }
            b'"' => {
                self.pos += 1;
                let raw = self.scan_delimited(b'"', b'"', true, line)?;
                let parts = parse_dq(raw, line, false)?;
                self.string_or_label(parts, line, spaced);
            }
            b'\'' => {
                self.pos += 1;
                let raw = self.scan_delimited(b'\'', b'\'', false, line)?;
                let parts = vec![StrPart::Lit(unescape_sq(raw, b'\''))];
                self.string_or_label(parts, line, spaced);
            }
            b'`' => {
                self.pos += 1;
                let raw = self.scan_delimited(b'`', b'`', true, line)?;
                let parts = parse_dq(raw, line, false)?;
                self.push(Tok::XStr(parts), line, spaced);
            }
            b':' if self.peek(1) == b'"' => {
                self.pos += 2;
                let raw = self.scan_delimited(b'"', b'"', true, line)?;
                let parts = parse_dq(raw, line, false)?;
                self.push(Tok::DSym(parts), line, spaced);
            }
            b':' if self.peek(1) == b'\'' => {
                self.pos += 2;
                let raw = self.scan_delimited(b'\'', b'\'', false, line)?;
                self.push(Tok::Sym(unescape_sq(raw, b'\'')), line, spaced);
            }
            b':' if is_ident_start(self.peek(1)) => {
                self.pos += 1;
                let start = self.pos;
                while is_ident_char(self.peek(0)) {
                    self.pos += 1;
                }
                if matches!(self.peek(0), b'?' | b'!' | b'=')
                    && !matches!(self.peek(1), b'=' | b'>' | b'~')
                {
                    self.pos += 1;
                }
                self.push(
                    Tok::Sym(self.src[start..self.pos].to_string()),
                    line,
                    spaced,
                );
            }
            b':' if !self.prev_is_value() && self.operator_symbol().is_some() => {
                let op = self.operator_symbol().expect("checked");
                self.pos += 1 + op.len();
                self.push(Tok::Sym(op.to_string()), line, spaced);
            }
            b'/' if !self.prev_is_value() || self.prev_is_command(spaced) => {
                self.pos += 1;
                let raw = self.scan_delimited(b'/', b'/', true, line)?;
                let parts = regex_parts(parse_dq(raw, line, true)?, self.regex_flags());
                self.push(Tok::Regex(parts), line, spaced);
            }
            b'%' if (!self.prev_is_value() || self.prev_is_command(spaced))
                && self.percent_literal_start() =>
            {
                self.percent_literal(line, spaced)?;
            }
            b'<' if self.peek(1) == b'<' && self.heredoc_start(spaced) => {
                self.heredoc(line, spaced)?;
            }
            _ => {
                let rest = &self.b[self.pos..];
                let Some(op) = OPS.iter().find(|op| rest.starts_with(op.as_bytes())) else {
                    let ch = self.src[self.pos..].chars().next().unwrap_or('?');
                    return Err(syntax(
                        line,
                        format!(
                            "unexpected character `{ch}`; ferment's Ruby subset cannot read it. This version of ferment cannot install it yet; update with `fm self-update`, or report the construct"
                        ),
                    ));
                };
                self.pos += op.len();
                self.push(Tok::Op(op), line, spaced);
            }
        }
        Ok(())
    }

    /// `:+`, `:<=>`, `:[]` and other operator symbols after a `:`.
    fn operator_symbol(&self) -> Option<&'static str> {
        const OP_SYMS: &[&str] = &[
            "[]=", "[]", "<=>", "===", "==", "=~", "!=", "**", "<<", ">>", "<=", ">=", "+", "-",
            "*", "/", "%", "<", ">", "!", "&", "|", "^", "~",
        ];
        let rest = &self.b[self.pos + 1..];
        OP_SYMS
            .iter()
            .find(|op| rest.starts_with(op.as_bytes()))
            .copied()
    }

    fn string_or_label(&mut self, parts: Vec<StrPart>, line: usize, spaced: bool) {
        if self.peek(0) == b':'
            && self.peek(1) != b':'
            && matches!(self.peek(1), b' ' | b'\t' | b'\n')
        {
            self.pos += 1;
            self.push(Tok::StrLabel(parts), line, spaced);
        } else {
            self.push(Tok::Str(parts), line, spaced);
        }
    }

    fn number(&mut self, spaced: bool) -> Result<(), Error> {
        let line = self.line;
        let start = self.pos;
        let radix = if self.peek(0) == b'0' {
            match self.peek(1) {
                b'x' | b'X' => 16,
                b'b' | b'B' => 2,
                b'o' | b'O' => 8,
                b'0'..=b'7' => 8,
                _ => 10,
            }
        } else {
            10
        };
        if radix != 10 {
            self.pos += if self.peek(1).is_ascii_digit() { 1 } else { 2 };
            let digits_start = self.pos;
            while self.peek(0).is_ascii_alphanumeric() || self.peek(0) == b'_' {
                self.pos += 1;
            }
            let digits: String = self.src[digits_start..self.pos]
                .chars()
                .filter(|c| *c != '_')
                .collect();
            let n = i64::from_str_radix(&digits, radix).map_err(|_| {
                syntax(
                    line,
                    format!("`{}` is not a valid number", &self.src[start..self.pos]),
                )
            })?;
            self.push(Tok::Int(n), line, spaced);
            return Ok(());
        }
        while self.peek(0).is_ascii_digit() || self.peek(0) == b'_' {
            self.pos += 1;
        }
        let mut float = false;
        if self.peek(0) == b'.' && self.peek(1).is_ascii_digit() {
            float = true;
            self.pos += 1;
            while self.peek(0).is_ascii_digit() || self.peek(0) == b'_' {
                self.pos += 1;
            }
        }
        if matches!(self.peek(0), b'e' | b'E')
            && (self.peek(1).is_ascii_digit()
                || (matches!(self.peek(1), b'+' | b'-') && self.peek(2).is_ascii_digit()))
        {
            float = true;
            self.pos += 2;
            while self.peek(0).is_ascii_digit() {
                self.pos += 1;
            }
        }
        let text: String = self.src[start..self.pos]
            .chars()
            .filter(|c| *c != '_')
            .collect();
        let tok = if float {
            Tok::Float(
                text.parse()
                    .map_err(|_| syntax(line, format!("`{text}` is not a valid number")))?,
            )
        } else {
            Tok::Int(text.parse().map_err(|_| {
                syntax(
                    line,
                    format!("`{text}` is not a valid integer (too large?)"),
                )
            })?)
        };
        self.push(tok, line, spaced);
        Ok(())
    }

    fn percent_literal_start(&self) -> bool {
        let c1 = self.peek(1);
        let c2 = self.peek(2);
        let is_delim = |c: u8| matches!(c, b'(' | b'[' | b'{' | b'<' | b'|' | b'!' | b'/');
        (matches!(c1, b'w' | b'W' | b'i' | b'I' | b'q' | b'Q' | b'r' | b'x') && is_delim(c2))
            || is_delim(c1)
    }

    fn percent_literal(&mut self, line: usize, spaced: bool) -> Result<(), Error> {
        self.pos += 1;
        let kind = if self.peek(0).is_ascii_alphabetic() {
            self.pos += 1;
            self.b[self.pos - 1]
        } else {
            b'Q'
        };
        let open = self.peek(0);
        let close = match open {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            b'<' => b'>',
            c => c,
        };
        self.pos += 1;
        let interpolate = matches!(kind, b'Q' | b'W' | b'I' | b'r' | b'x');
        let raw = self.scan_delimited(open, close, interpolate, line)?;
        let tok = match kind {
            b'w' => Tok::Words(raw.split_whitespace().map(str::to_string).collect()),
            b'W' => {
                // Split on whitespace outside `#{...}`, then interpolate each word.
                let mut words: Vec<String> = Vec::new();
                let mut current = String::new();
                let mut depth = 0usize;
                let mut chars = raw.chars().peekable();
                while let Some(c) = chars.next() {
                    if depth == 0 && c.is_whitespace() {
                        if !current.is_empty() {
                            words.push(std::mem::take(&mut current));
                        }
                        continue;
                    }
                    if c == '#' && chars.peek() == Some(&'{') {
                        depth += 1;
                        current.push(c);
                        current.push(chars.next().expect("brace"));
                        continue;
                    }
                    if depth > 0 && c == '{' {
                        depth += 1;
                    } else if depth > 0 && c == '}' {
                        depth -= 1;
                    }
                    current.push(c);
                }
                if !current.is_empty() {
                    words.push(current);
                }
                let parts: Result<Vec<Vec<StrPart>>, Error> = words
                    .iter()
                    .map(|word| parse_dq(word, line, false))
                    .collect();
                Tok::DWords(parts?)
            }
            b'i' | b'I' => Tok::Symbols(raw.split_whitespace().map(str::to_string).collect()),
            b'q' => Tok::Str(vec![StrPart::Lit(unescape_sq(raw, close))]),
            b'r' => {
                let parts = parse_dq(raw, line, true)?;
                Tok::Regex(regex_parts(parts, self.regex_flags()))
            }
            b'x' => Tok::XStr(parse_dq(raw, line, false)?),
            _ => Tok::Str(parse_dq(raw, line, false)?),
        };
        self.push(tok, line, spaced);
        Ok(())
    }

    fn heredoc_start(&self, spaced: bool) -> bool {
        let c2 = self.peek(2);
        let id_start = |c: u8| c.is_ascii_alphabetic() || c == b'_' || c == b'"' || c == b'\'';
        if matches!(c2, b'~' | b'-') {
            return id_start(self.peek(3))
                && (!self.prev_is_value() || self.prev_is_command(spaced));
        }
        (c2.is_ascii_uppercase() || c2 == b'"' || c2 == b'\'')
            && (!self.prev_is_value() || self.prev_is_command(spaced))
    }

    fn heredoc(&mut self, line: usize, spaced: bool) -> Result<(), Error> {
        self.pos += 2;
        let mut squiggly = false;
        let mut indented_end = false;
        match self.peek(0) {
            b'~' => {
                squiggly = true;
                indented_end = true;
                self.pos += 1;
            }
            b'-' => {
                indented_end = true;
                self.pos += 1;
            }
            _ => {}
        }
        let mut interpolate = true;
        let id = match self.peek(0) {
            q @ (b'"' | b'\'') => {
                interpolate = q == b'"';
                self.pos += 1;
                let start = self.pos;
                while self.peek(0) != q {
                    if self.peek(0) == 0 || self.peek(0) == b'\n' {
                        return Err(syntax(line, "unterminated heredoc identifier".into()));
                    }
                    self.pos += 1;
                }
                let id = self.src[start..self.pos].to_string();
                self.pos += 1;
                id
            }
            _ => {
                let start = self.pos;
                while is_ident_char(self.peek(0)) {
                    self.pos += 1;
                }
                self.src[start..self.pos].to_string()
            }
        };
        self.heredocs.push(Heredoc {
            token: self.toks.len(),
            id,
            indented_end,
            squiggly,
            interpolate,
        });
        self.push(Tok::Str(Vec::new()), line, spaced);
        Ok(())
    }

    /// Scan to the closing delimiter and return the raw text between the
    /// delimiters. Nested brackets of the same kind and `#{...}` (when
    /// interpolating) are skipped as a whole. Counts newlines.
    /// Consume the flags after a regex literal; keep `i`, `m` and `x`.
    fn regex_flags(&mut self) -> String {
        let mut flags = String::new();
        while self.peek(0).is_ascii_alphabetic() {
            let flag = self.peek(0) as char;
            if matches!(flag, 'i' | 'm' | 'x') && !flags.contains(flag) {
                flags.push(flag);
            }
            self.pos += 1;
        }
        flags
    }

    fn scan_delimited(
        &mut self,
        open: u8,
        close: u8,
        interpolate: bool,
        line: usize,
    ) -> Result<&'s str, Error> {
        let start = self.pos;
        let mut depth = 0usize;
        loop {
            let c = self.peek(0);
            match c {
                0 => {
                    return Err(syntax(
                        line,
                        format!(
                            "string or literal starting here is never closed with `{}`",
                            close as char
                        ),
                    ));
                }
                b'\\' => {
                    if self.peek(1) == b'\n' {
                        self.line += 1;
                    }
                    self.pos += 2;
                }
                b'\n' => {
                    self.line += 1;
                    self.pos += 1;
                }
                b'#' if interpolate && self.peek(1) == b'{' => {
                    self.pos += 2;
                    self.skip_interpolation(line)?;
                }
                _ if c == close && depth == 0 => {
                    let raw = &self.src[start..self.pos];
                    self.pos += 1;
                    return Ok(raw);
                }
                _ if c == close => {
                    depth -= 1;
                    self.pos += 1;
                }
                _ if c == open && open != close => {
                    depth += 1;
                    self.pos += 1;
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Skip the body of `#{ ... }` (the `#{` is already consumed), including
    /// nested braces and string literals inside it.
    fn skip_interpolation(&mut self, line: usize) -> Result<(), Error> {
        let mut depth = 0usize;
        loop {
            match self.peek(0) {
                0 => {
                    return Err(syntax(
                        line,
                        "`#{` interpolation is never closed with `}`".into(),
                    ));
                }
                b'\n' => {
                    self.line += 1;
                    self.pos += 1;
                }
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' if depth == 0 => {
                    self.pos += 1;
                    return Ok(());
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                }
                q @ (b'"' | b'\'') => {
                    self.pos += 1;
                    self.scan_delimited(q, q, q == b'"', line)?;
                }
                _ => self.pos += 1,
            }
        }
    }
}

/// Unescape a single-quoted literal body: only `\\` and `\<delimiter>`.
fn unescape_sq(raw: &str, close: u8) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && (b[i + 1] == b'\\' || b[i + 1] == close) {
            out.push(b[i + 1]);
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Split a double-quoted body into literal text and `#{...}` code, processing
/// escapes. In regex mode escapes are kept verbatim.
pub(crate) fn parse_dq(raw: &str, mut line: usize, regex: bool) -> Result<Vec<StrPart>, Error> {
    let b = raw.as_bytes();
    let mut parts = Vec::new();
    let mut lit: Vec<u8> = Vec::new();
    let mut i = 0;
    let flush = |lit: &mut Vec<u8>, parts: &mut Vec<StrPart>| {
        if !lit.is_empty() {
            let s = String::from_utf8(std::mem::take(lit))
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            parts.push(StrPart::Lit(s));
        }
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
        }
        if c == b'\\' && i + 1 < b.len() {
            let e = b[i + 1];
            i += 2;
            if regex {
                if e != b'/' {
                    lit.push(b'\\');
                }
                lit.push(e);
                continue;
            }
            match e {
                b'n' => lit.push(b'\n'),
                b't' => lit.push(b'\t'),
                b'r' => lit.push(b'\r'),
                b'e' => lit.push(0x1b),
                b's' => lit.push(b' '),
                b'0' => lit.push(0),
                b'a' => lit.push(7),
                b'b' => lit.push(8),
                b'f' => lit.push(12),
                b'v' => lit.push(11),
                b'\n' => line += 1,
                b'u' => {
                    let (code, used) = if b.get(i) == Some(&b'{') {
                        let end = raw[i..].find('}').map_or(b.len(), |k| i + k);
                        let hex = raw.get(i + 1..end).unwrap_or("");
                        (u32::from_str_radix(hex, 16).ok(), end + 1 - i)
                    } else {
                        let end = (i + 4).min(b.len());
                        let hex = raw.get(i..end).unwrap_or("");
                        (u32::from_str_radix(hex, 16).ok(), end - i)
                    };
                    let ch = code
                        .and_then(char::from_u32)
                        .ok_or_else(|| syntax(line, "invalid `\\u` escape in string".into()))?;
                    let mut buf = [0u8; 4];
                    lit.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    i += used;
                }
                other => lit.push(other),
            }
            continue;
        }
        if c == b'#' && b.get(i + 1) == Some(&b'{') {
            flush(&mut lit, &mut parts);
            let start = i + 2;
            let mut depth = 0usize;
            let mut j = start;
            let mut quote: u8 = 0;
            while j < b.len() {
                let d = b[j];
                if quote != 0 {
                    if d == b'\\' {
                        j += 1;
                    } else if d == quote {
                        quote = 0;
                    }
                } else if d == b'"' || d == b'\'' {
                    quote = d;
                } else if d == b'{' {
                    depth += 1;
                } else if d == b'}' {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                j += 1;
            }
            parts.push(StrPart::Code(raw[start..j].to_string(), line));
            line += raw[start..j.min(b.len())].matches('\n').count();
            i = j + 1;
            continue;
        }
        lit.push(c);
        i += 1;
    }
    flush(&mut lit, &mut parts);
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        lex(src, 1).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn squiggly_heredoc_keeps_shell_dollar_braces() {
        let src = "x <<~EOS\n  a ${#${(j. .)w}} #{y}\n    b\nEOS\nz\n";
        let t = toks(src);
        assert_eq!(
            t[1],
            Tok::Str(vec![
                StrPart::Lit("a ${#${(j. .)w}} ".into()),
                StrPart::Code("y".into(), 2),
                StrPart::Lit("\n  b\n".into()),
            ])
        );
        assert_eq!(t[2], Tok::Nl);
        assert_eq!(t[3], Tok::Ident("z".into()));
    }

    #[test]
    fn method_names_labels_and_ternary() {
        let t = toks("a = Hardware::CPU.arm? ? \"x\" : \"y\"\n");
        assert!(t.contains(&Tok::Ident("arm?".into())));
        assert!(t.contains(&Tok::Op("?")));
        assert!(t.contains(&Tok::Op(":")));
        let t = toks("{ \"aarch64-apple-darwin\": {}, b: 1 }");
        assert!(matches!(t[1], Tok::StrLabel(_)));
        assert!(t.contains(&Tok::Label("b".into())));
    }

    #[test]
    fn path_division_and_regex() {
        let t = toks("bin/\"x\"\nregex(%r{href=.*?/tag/v?(\\d+)[\"' >]}i)\n");
        assert_eq!(t[1], Tok::Op("/"));
        assert!(t.iter().any(|t| matches!(t, Tok::Regex(_))));
    }

    #[test]
    fn octal_and_comment() {
        assert_eq!(toks("0755 # c\n")[0], Tok::Int(0o755));
    }
}
