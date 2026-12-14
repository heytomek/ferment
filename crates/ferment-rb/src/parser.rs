//! Recursive-descent parser for the Ruby subset.
//!
//! Like Ruby, the parser tracks which names are local variables, because
//! `foo -1` is a call with an argument when `foo` is a method but a
//! subtraction when `foo` is a local variable.

use crate::ast::{Block, Kind, Node, Param};
use crate::lexer::{StrPart, Tok, Token, lex};
use crate::{Error, ErrorKind};

type R<T> = Result<T, Error>;

/// Binary operator levels, loosest first. `&&` and `||` become `And`/`Or`.
const LEVELS: &[&[&str]] = &[
    &["||"],
    &["&&"],
    &["<=>", "==", "===", "!=", "=~", "!~"],
    &["<", "<=", ">", ">="],
    &["|", "^"],
    &["&"],
    &["<<", ">>"],
    &["+", "-"],
    &["*", "/", "%"],
];

const OP_ASSIGN: &[&str] = &[
    "+=", "-=", "*=", "/=", "%=", "**=", "||=", "&&=", "|=", "&=", "^=", "<<=", ">>=",
];

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// Local variable scopes; `true` marks a `def`/`class` boundary that hides outer locals.
    scopes: Vec<(Vec<String>, bool)>,
    /// While parsing command arguments, a `do` belongs to the outer command.
    no_do: usize,
    /// Nesting of expressions, so that tap code nested thousands of levels
    /// deep is a syntax error instead of a stack overflow.
    depth: usize,
}

/// How deep expressions, blocks and interpolations may nest.
const MAX_DEPTH: usize = 32;

pub(crate) fn parse(src: &str) -> R<Vec<Node>> {
    let mut p = Parser {
        toks: lex(src, 1)?,
        pos: 0,
        scopes: vec![(Vec::new(), true)],
        no_do: 0,
        depth: 0,
    };
    let body = p.stmts(&[])?;
    if !matches!(p.peek(), Tok::Eof) {
        return Err(p.unexpected("a statement"));
    }
    Ok(body)
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Ident(s) | Tok::Const(s) | Tok::IVar(s) | Tok::GVar(s) => format!("`{s}`"),
        Tok::Label(s) => format!("`{s}:`"),
        Tok::StrLabel(_) => "a string hash key".into(),
        Tok::Int(n) => format!("`{n}`"),
        Tok::Float(f) => format!("`{f}`"),
        Tok::Str(_) => "a string".into(),
        Tok::XStr(_) => "a backtick command".into(),
        Tok::Sym(s) => format!("`:{s}`"),
        Tok::DSym(_) => "a symbol".into(),
        Tok::Regex(_) => "a regular expression".into(),
        Tok::Words(_) | Tok::DWords(_) | Tok::Symbols(_) => "a `%w`/`%i` list".into(),
        Tok::Kw(k) => format!("`{k}`"),
        Tok::Op(o) => format!("`{o}`"),
        Tok::Nl => "the end of the line".into(),
        Tok::Eof => "the end of the file".into(),
    }
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        self.toks.get(self.pos + n).map_or(&Tok::Eof, |t| &t.tok)
    }

    fn line(&self) -> usize {
        self.toks[self.pos].line
    }

    fn spaced(&self) -> bool {
        self.toks[self.pos].spaced
    }

    fn advance(&mut self) -> Tok {
        let t = std::mem::replace(&mut self.toks[self.pos].tok, Tok::Nl);
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn at_op(&self, op: &str) -> bool {
        matches!(self.peek(), Tok::Op(o) if *o == op)
    }

    fn at_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Kw(k) if *k == kw)
    }

    fn eat_op(&mut self, op: &str) -> bool {
        let yes = self.at_op(op);
        if yes {
            self.advance();
        }
        yes
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let yes = self.at_kw(kw);
        if yes {
            self.advance();
        }
        yes
    }

    fn skip_nl(&mut self) {
        while matches!(self.peek(), Tok::Nl) && self.pos + 1 < self.toks.len() {
            self.advance();
        }
    }

    fn unexpected(&self, expected: &str) -> Error {
        Error::new(
            ErrorKind::Syntax,
            self.line(),
            format!(
                "unexpected {}; expected {expected}. If the file is valid Ruby, ferment's Ruby subset does not support this syntax. This version of ferment cannot install it yet; update with `fm self-update`, or report the construct",
                describe(self.peek())
            ),
        )
    }

    fn expect_op(&mut self, op: &str) -> R<()> {
        if self.eat_op(op) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("`{op}`")))
        }
    }

    fn expect_kw(&mut self, kw: &str, opened: usize) -> R<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Syntax,
                self.line(),
                format!(
                    "unexpected {}; expected `{kw}` to close the block opened on line {opened}",
                    describe(self.peek())
                ),
            ))
        }
    }

    fn is_local(&self, name: &str) -> bool {
        for (names, barrier) in self.scopes.iter().rev() {
            if names.iter().any(|n| n == name) {
                return true;
            }
            if *barrier {
                return false;
            }
        }
        false
    }

    fn declare(&mut self, name: &str) {
        if !self.is_local(name) {
            self.scopes
                .last_mut()
                .expect("scope")
                .0
                .push(name.to_string());
        }
    }

    fn at_end(&self, ends: &[&str]) -> bool {
        match self.peek() {
            Tok::Eof => true,
            Tok::Kw(k) => ends.contains(k),
            Tok::Op(o) => ends.contains(o),
            _ => false,
        }
    }

    fn stmts(&mut self, ends: &[&str]) -> R<Vec<Node>> {
        let mut out = Vec::new();
        loop {
            while matches!(self.peek(), Tok::Nl | Tok::Op(";")) && self.pos + 1 < self.toks.len() {
                self.advance();
            }
            if self.at_end(ends) {
                break;
            }
            out.push(self.stmt()?);
            if matches!(self.peek(), Tok::Nl | Tok::Op(";")) {
                continue;
            }
            if self.at_end(ends) {
                break;
            }
            return Err(self.unexpected("the end of the statement"));
        }
        Ok(out)
    }

    fn stmt(&mut self) -> R<Node> {
        let mut node = if self.at_op("*") && matches!(self.peek_at(1), Tok::Ident(_)) {
            // `*a, b = value`
            let line = self.line();
            self.advance();
            let first = self.expr_stmt()?;
            self.multi_assign(Some(first), line)?
        } else {
            self.expr_stmt()?
        };
        if self.at_op(",") {
            let line = node.line;
            node = match node.kind {
                // `x = a, b` assigns an array.
                Kind::Assign { name, value } => {
                    let mut items = vec![*value];
                    while self.eat_op(",") {
                        self.skip_nl();
                        items.push(self.expr()?);
                    }
                    let value = Box::new(Node::new(Kind::Array(items), line));
                    Node::new(Kind::Assign { name, value }, line)
                }
                Kind::Var(_) | Kind::Call { recv: None, .. } => {
                    let mut targets = vec![node];
                    let mut splat = None;
                    while self.eat_op(",") {
                        if self.at_op("=") {
                            break;
                        }
                        if self.eat_op("*") {
                            splat = Some(targets.len());
                        }
                        targets.push(self.ternary()?);
                    }
                    let names = targets
                        .into_iter()
                        .map(|t| match t.kind {
                            Kind::Var(name) => Ok(name),
                            Kind::Call {
                                recv: None,
                                name,
                                args,
                                block: None,
                                ..
                            } if args.is_empty() => Ok(name),
                            _ => Err(Error::new(
                                ErrorKind::Unsupported,
                                line,
                                "multiple assignment to something other than local variables is not supported by ferment's Ruby subset. This version of ferment cannot install it yet; update with `fm self-update`, or report the construct".to_string(),
                            )),
                        })
                        .collect::<R<Vec<String>>>()?;
                    self.finish_multi_assign(names, splat, line)?
                }
                _ => node,
            };
        }
        loop {
            let line = self.line();
            let Tok::Kw(kw) = self.peek() else { break };
            let kw = *kw;
            match kw {
                "if" | "unless" => {
                    self.advance();
                    let cond = self.expr_stmt()?;
                    node = if kw == "if" {
                        Node::new(
                            Kind::If {
                                cond: Box::new(cond),
                                then: vec![node],
                                els: vec![],
                            },
                            line,
                        )
                    } else {
                        Node::new(
                            Kind::If {
                                cond: Box::new(cond),
                                then: vec![],
                                els: vec![node],
                            },
                            line,
                        )
                    };
                }
                "while" | "until" => {
                    self.advance();
                    let cond = self.expr_stmt()?;
                    node = Node::new(
                        Kind::While {
                            cond: Box::new(cond),
                            body: vec![node],
                            until: kw == "until",
                        },
                        line,
                    );
                }
                "rescue" => {
                    self.advance();
                    let fallback = self.expr_stmt()?;
                    let guarded = |body: Node, fallback: Node| {
                        Node::new(
                            Kind::Begin {
                                body: vec![body],
                                rescues: vec![crate::ast::Rescue {
                                    var: None,
                                    body: vec![fallback],
                                }],
                                else_body: Vec::new(),
                                ensure: Vec::new(),
                            },
                            line,
                        )
                    };
                    // `x = a rescue b` is `x = (a rescue b)`.
                    node = match node.kind {
                        Kind::Assign { name, value } => Node::new(
                            Kind::Assign {
                                name,
                                value: Box::new(guarded(*value, fallback)),
                            },
                            line,
                        ),
                        Kind::IVarAssign { name, value } => Node::new(
                            Kind::IVarAssign {
                                name,
                                value: Box::new(guarded(*value, fallback)),
                            },
                            line,
                        ),
                        kind => guarded(Node::new(kind, line), fallback),
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    /// After `*first`: the rest of `*a, b = value`.
    fn multi_assign(&mut self, first: Option<Node>, line: usize) -> R<Node> {
        let mut names = Vec::new();
        if let Some(Node {
            kind: Kind::Var(name) | Kind::Call { name, .. },
            ..
        }) = first
        {
            names.push(name);
        }
        while self.eat_op(",") {
            match self.advance() {
                Tok::Ident(name) => names.push(name),
                _ => return Err(self.unexpected("a variable name")),
            }
        }
        self.finish_multi_assign(names, Some(0), line)
    }

    /// `= value[, value...]` of a multiple assignment to `names`.
    fn finish_multi_assign(
        &mut self,
        names: Vec<String>,
        splat: Option<usize>,
        line: usize,
    ) -> R<Node> {
        self.expect_op("=")?;
        self.skip_nl();
        let mut items = vec![self.expr()?];
        while self.eat_op(",") {
            self.skip_nl();
            items.push(self.expr()?);
        }
        let value = if items.len() == 1 {
            items.pop().expect("one value")
        } else {
            Node::new(Kind::Array(items), line)
        };
        for name in &names {
            self.declare(name);
        }
        Ok(Node::new(
            Kind::MultiAssign {
                targets: names,
                splat,
                value: Box::new(value),
            },
            line,
        ))
    }

    fn expr_stmt(&mut self) -> R<Node> {
        let mut lhs = self.not_expr()?;
        loop {
            let line = self.line();
            if self.eat_kw("and") {
                self.skip_nl();
                let rhs = self.not_expr()?;
                lhs = Node::new(Kind::And(Box::new(lhs), Box::new(rhs)), line);
            } else if self.eat_kw("or") {
                self.skip_nl();
                let rhs = self.not_expr()?;
                lhs = Node::new(Kind::Or(Box::new(lhs), Box::new(rhs)), line);
            } else {
                return Ok(lhs);
            }
        }
    }

    fn not_expr(&mut self) -> R<Node> {
        let line = self.line();
        if self.eat_kw("not") {
            let e = self.not_expr()?;
            return Ok(Node::new(Kind::Not(Box::new(e)), line));
        }
        self.expr()
    }

    fn expr(&mut self) -> R<Node> {
        let lhs = self.ternary()?;
        let line = self.line();
        if self.at_op("=") {
            self.advance();
            self.skip_nl();
            if let Kind::Call {
                recv: None,
                name,
                args,
                block: None,
                ..
            } = &lhs.kind
                && args.is_empty()
            {
                let name = name.clone();
                self.declare(&name);
            }
            if let Kind::Var(name) = &lhs.kind {
                let name = name.clone();
                self.declare(&name);
            }
            let value = Box::new(self.expr()?);
            let kind = match lhs.kind {
                Kind::Var(name) => Kind::Assign { name, value },
                Kind::Call {
                    recv: None,
                    name,
                    args,
                    block: None,
                    ..
                } if args.is_empty() && !name.ends_with(['?', '!']) => Kind::Assign { name, value },
                Kind::IVar(name) => Kind::IVarAssign { name, value },
                Kind::Const { scope: None, name } => Kind::ConstAssign { name, value },
                Kind::Call {
                    recv: Some(recv),
                    name,
                    args,
                    block: None,
                    ..
                } if name == "[]" => Kind::IndexAssign { recv, args, value },
                Kind::Call {
                    recv: Some(recv),
                    name,
                    args,
                    block: None,
                    ..
                } if args.is_empty() => Kind::AttrAssign { recv, name, value },
                _ => {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        line,
                        "the left side of `=` is not a variable, constant, index or attribute"
                            .to_string(),
                    ));
                }
            };
            return Ok(Node::new(kind, line));
        }
        if let Tok::Op(op) = self.peek()
            && OP_ASSIGN.contains(op)
        {
            let op = op.trim_end_matches('=').to_string();
            self.advance();
            self.skip_nl();
            let target = match lhs.kind {
                Kind::Call {
                    recv: None,
                    name,
                    args,
                    block: None,
                    ..
                } if args.is_empty() => {
                    self.declare(&name);
                    Node::new(Kind::Var(name), lhs.line)
                }
                Kind::Var(_) | Kind::IVar(_) | Kind::Const { .. } | Kind::Call { .. } => lhs,
                _ => {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        line,
                        format!("the left side of `{op}=` cannot be assigned"),
                    ));
                }
            };
            let value = self.expr()?;
            return Ok(Node::new(
                Kind::OpAssign {
                    target: Box::new(target),
                    op,
                    value: Box::new(value),
                },
                line,
            ));
        }
        Ok(lhs)
    }

    fn ternary(&mut self) -> R<Node> {
        let cond = self.range()?;
        if !self.at_op("?") {
            return Ok(cond);
        }
        let line = self.line();
        self.advance();
        self.skip_nl();
        let a = self.ternary()?;
        self.skip_nl();
        // `c ? x :y` lexes `:y` as a symbol; Ruby does the same, so require `:` here.
        self.expect_op(":")?;
        self.skip_nl();
        let b = self.ternary()?;
        Ok(Node::new(
            Kind::If {
                cond: Box::new(cond),
                then: vec![a],
                els: vec![b],
            },
            line,
        ))
    }

    fn range(&mut self) -> R<Node> {
        let lhs = self.binary(0)?;
        if self.at_op("..") || self.at_op("...") {
            let line = self.line();
            let exclusive = self.at_op("...");
            self.advance();
            let hi = if self.range_ends_here() {
                None
            } else {
                Some(Box::new(self.binary(0)?))
            };
            return Ok(Node::new(
                Kind::Range {
                    lo: Some(Box::new(lhs)),
                    hi,
                    exclusive,
                },
                line,
            ));
        }
        Ok(lhs)
    }

    /// After `..`: an endless range ends at a closing bracket, a separator
    /// or the end of the line.
    fn range_ends_here(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Nl
                | Tok::Eof
                | Tok::Op(")" | "]" | "," | ";" | "}")
                | Tok::Kw("then" | "do" | "end")
        )
    }

    fn binary(&mut self, level: usize) -> R<Node> {
        if level == LEVELS.len() {
            return self.unary();
        }
        let mut lhs = self.binary(level + 1)?;
        while let Tok::Op(op) = self.peek() {
            let op = *op;
            if !LEVELS[level].contains(&op) {
                break;
            }
            let line = self.line();
            self.advance();
            self.skip_nl();
            let rhs = self.binary(level + 1)?;
            lhs = match op {
                "||" => Node::new(Kind::Or(Box::new(lhs), Box::new(rhs)), line),
                "&&" => Node::new(Kind::And(Box::new(lhs), Box::new(rhs)), line),
                _ => Node::new(
                    Kind::Call {
                        recv: Some(Box::new(lhs)),
                        name: op.to_string(),
                        args: vec![rhs],
                        block: None,
                        safe_nav: false,
                    },
                    line,
                ),
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> R<Node> {
        if self.depth >= MAX_DEPTH {
            return Err(Error::new(
                ErrorKind::Syntax,
                self.line(),
                format!("expressions nest more than {MAX_DEPTH} levels deep"),
            ));
        }
        self.depth += 1;
        let node = self.unary_inner();
        self.depth -= 1;
        node
    }

    fn unary_inner(&mut self) -> R<Node> {
        let line = self.line();
        match self.peek() {
            Tok::Op("!") => {
                self.advance();
                let e = self.unary()?;
                Ok(Node::new(Kind::Not(Box::new(e)), line))
            }
            Tok::Op("-") => {
                self.advance();
                match self.peek() {
                    Tok::Int(n) if !self.spaced() => {
                        let n = -*n;
                        self.advance();
                        self.pow(Node::new(Kind::Int(n), line))
                    }
                    Tok::Float(f) if !self.spaced() => {
                        let f = -*f;
                        self.advance();
                        self.pow(Node::new(Kind::Float(f), line))
                    }
                    _ => {
                        let e = self.unary()?;
                        Ok(Node::new(
                            Kind::Call {
                                recv: Some(Box::new(e)),
                                name: "-@".into(),
                                args: vec![],
                                block: None,
                                safe_nav: false,
                            },
                            line,
                        ))
                    }
                }
            }
            Tok::Op("+") => {
                self.advance();
                self.unary()
            }
            Tok::Op("~") => {
                self.advance();
                self.unary()?;
                Ok(Node::new(
                    Kind::Unsupported("the `~` operator".into()),
                    line,
                ))
            }
            Tok::Kw("defined?") => {
                self.advance();
                let expr = self.unary()?;
                Ok(Node::new(Kind::Defined(Box::new(expr)), line))
            }
            _ => {
                let base = self.postfix()?;
                self.pow(base)
            }
        }
    }

    fn pow(&mut self, base: Node) -> R<Node> {
        if self.at_op("**") {
            let line = self.line();
            self.advance();
            let rhs = self.unary()?;
            return Ok(Node::new(
                Kind::Call {
                    recv: Some(Box::new(base)),
                    name: "**".into(),
                    args: vec![rhs],
                    block: None,
                    safe_nav: false,
                },
                line,
            ));
        }
        Ok(base)
    }

    fn postfix(&mut self) -> R<Node> {
        let mut node = self.primary()?;
        loop {
            let line = self.line();
            match self.peek() {
                Tok::Op(op @ ("." | "&.")) => {
                    let safe_nav = *op == "&.";
                    self.advance();
                    self.skip_nl();
                    let name = match self.advance() {
                        Tok::Ident(s) | Tok::Const(s) => s,
                        Tok::Kw(k) => k.to_string(),
                        Tok::Label(s) => {
                            // `a.b: c` never happens in practice; treat as a syntax error.
                            return Err(Error::new(
                                ErrorKind::Syntax,
                                line,
                                format!("unexpected `{s}:` after `.`"),
                            ));
                        }
                        Tok::Op("(") => {
                            return Err(Error::new(
                                ErrorKind::Unsupported,
                                line,
                                "`.()` calls are not supported by ferment's Ruby subset. This version of ferment cannot install it yet; update with `fm self-update`, or report the construct".to_string(),
                            ));
                        }
                        // `x.[](i)`: the index method called by name.
                        Tok::Op("[") if self.at_op("]") => {
                            self.advance();
                            "[]".to_string()
                        }
                        Tok::Op(o) => o.to_string(),
                        other => {
                            return Err(Error::new(
                                ErrorKind::Syntax,
                                line,
                                format!(
                                    "unexpected {} after `.`; expected a method name",
                                    describe(&other)
                                ),
                            ));
                        }
                    };
                    node = self.call_rest(Some(Box::new(node)), name, line, safe_nav)?;
                }
                Tok::Op("::") => {
                    self.advance();
                    match self.advance() {
                        Tok::Const(name) if !(self.at_op("(") && !self.spaced()) => {
                            node = Node::new(
                                Kind::Const {
                                    scope: Some(Box::new(node)),
                                    name,
                                },
                                line,
                            );
                        }
                        Tok::Const(name) | Tok::Ident(name) => {
                            node = self.call_rest(Some(Box::new(node)), name, line, false)?;
                        }
                        other => {
                            return Err(Error::new(
                                ErrorKind::Syntax,
                                line,
                                format!("unexpected {} after `::`", describe(&other)),
                            ));
                        }
                    }
                }
                Tok::Op("[")
                    if !self.spaced() || matches!(node.kind, Kind::Var(_) | Kind::IVar(_)) =>
                {
                    self.advance();
                    let args = self.arg_list(Some("]"))?;
                    node = Node::new(
                        Kind::Call {
                            recv: Some(Box::new(node)),
                            name: "[]".into(),
                            args,
                            block: None,
                            safe_nav: false,
                        },
                        line,
                    );
                }
                _ => return Ok(node),
            }
        }
    }

    /// Whether the current token can begin the first argument of a call
    /// written without parentheses (`bin.install "x"`).
    fn can_start_arg(&self) -> bool {
        let t = &self.toks[self.pos];
        if !t.spaced {
            return false;
        }
        let next_spaced = self.toks.get(self.pos + 1).is_none_or(|n| n.spaced);
        match &t.tok {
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
            | Tok::Symbols(_)
            | Tok::Label(_)
            | Tok::StrLabel(_) => true,
            Tok::Kw(k) => matches!(
                *k,
                "nil" | "true" | "false" | "self" | "not" | "defined?" | "__dir__" | "__FILE__"
            ),
            Tok::Op(op) => match *op {
                "[" | "(" => true,
                "-" | "*" | "&" | "**" | "::" | "!" | "->" => !next_spaced,
                _ => false,
            },
            _ => false,
        }
    }

    fn call_rest(
        &mut self,
        recv: Option<Box<Node>>,
        name: String,
        line: usize,
        safe_nav: bool,
    ) -> R<Node> {
        let mut args = Vec::new();
        if self.at_op("(") && !self.spaced() {
            self.advance();
            args = self.arg_list(Some(")"))?;
        } else if self.can_start_arg() {
            self.no_do += 1;
            let r = self.arg_list(None);
            self.no_do -= 1;
            args = r?;
        }
        let block = self.block_opt()?;
        Ok(Node::new(
            Kind::Call {
                recv,
                name,
                args,
                block,
                safe_nav,
            },
            line,
        ))
    }

    /// Arguments up to `close` (or, for command calls, up to the first token
    /// that does not continue the list). `k: v` and `k => v` pairs are
    /// collected into a trailing hash without braces.
    fn arg_list(&mut self, close: Option<&str>) -> R<Vec<Node>> {
        let saved = self.no_do;
        if close.is_some() {
            self.no_do = 0;
        }
        let mut args = Vec::new();
        let mut pairs = Vec::new();
        let hash_line = self.line();
        loop {
            if let Some(c) = close {
                self.skip_nl();
                if self.eat_op(c) {
                    break;
                }
            }
            let line = self.line();
            match self.peek().clone() {
                Tok::Op("*") => {
                    self.advance();
                    let e = self.expr()?;
                    args.push(Node::new(Kind::Splat(Box::new(e)), line));
                }
                Tok::Op("**") => {
                    self.advance();
                    let e = self.expr()?;
                    args.push(Node::new(Kind::DoubleSplat(Box::new(e)), line));
                }
                Tok::Op("&") => {
                    self.advance();
                    let e = self.expr()?;
                    args.push(Node::new(Kind::BlockPass(Box::new(e)), line));
                }
                Tok::Label(k) => {
                    self.advance();
                    self.skip_nl();
                    let value = if self.at_op(",") || close.is_some_and(|c| self.at_op(c)) {
                        if self.is_local(&k) {
                            Node::new(Kind::Var(k.clone()), line)
                        } else {
                            Node::new(
                                Kind::Call {
                                    recv: None,
                                    name: k.clone(),
                                    args: vec![],
                                    block: None,
                                    safe_nav: false,
                                },
                                line,
                            )
                        }
                    } else {
                        self.expr()?
                    };
                    pairs.push((Node::new(Kind::Sym(k), line), value));
                }
                Tok::StrLabel(parts) => {
                    self.advance();
                    self.skip_nl();
                    let key = self.dsym(parts, line)?;
                    pairs.push((key, self.expr()?));
                }
                _ => {
                    let e = self.expr()?;
                    if self.eat_op("=>") {
                        self.skip_nl();
                        let v = self.expr()?;
                        pairs.push((e, v));
                    } else {
                        args.push(e);
                    }
                }
            }
            if let Some(c) = close {
                self.skip_nl();
                if self.eat_op(",") {
                    continue;
                }
                self.expect_op(c)?;
                break;
            }
            if self.eat_op(",") {
                self.skip_nl();
                continue;
            }
            break;
        }
        self.no_do = saved;
        if !pairs.is_empty() {
            args.push(Node::new(
                Kind::Hash {
                    pairs,
                    braces: false,
                },
                hash_line,
            ));
        }
        Ok(args)
    }

    fn block_opt(&mut self) -> R<Option<Box<Block>>> {
        let line = self.line();
        let close = if self.at_op("{") {
            "}"
        } else if self.at_kw("do") && self.no_do == 0 {
            "end"
        } else {
            return Ok(None);
        };
        self.advance();
        let saved = self.no_do;
        self.no_do = 0;
        self.scopes.push((Vec::new(), false));
        let r = self.block_body(close, line);
        self.scopes.pop();
        self.no_do = saved;
        r.map(Some)
    }

    fn block_body(&mut self, close: &str, line: usize) -> R<Box<Block>> {
        self.skip_nl();
        let params = if self.eat_op("||") {
            Vec::new()
        } else if self.eat_op("|") {
            self.params("|")?
        } else {
            Vec::new()
        };
        let body = if close == "end" {
            self.body_with_rescue(line)?
        } else {
            let body = self.stmts(&["}"])?;
            self.expect_op("}")?;
            body
        };
        Ok(Box::new(Block { params, body, line }))
    }

    /// Statements up to `end`, where `rescue`/`ensure` clauses make the whole
    /// body unsupported.
    fn body_with_rescue(&mut self, opened: usize) -> R<Vec<Node>> {
        let body = self.stmts(&["end", "rescue", "ensure", "else"])?;
        let mut rescues = Vec::new();
        let mut else_body = Vec::new();
        let mut ensure = Vec::new();
        let mut clauses = false;
        while let Tok::Kw(kw @ ("rescue" | "ensure" | "else")) = self.peek() {
            let kw = *kw;
            clauses = true;
            self.advance();
            match kw {
                "rescue" => {
                    // `rescue A, B => e`, `rescue => e`, or a bare `rescue`.
                    let mut var = None;
                    while !matches!(
                        self.peek(),
                        Tok::Nl | Tok::Op(";") | Tok::Kw("then") | Tok::Eof
                    ) {
                        if self.eat_op("=>") {
                            if let Tok::Ident(name) = self.advance() {
                                self.declare(&name);
                                var = Some(name);
                            }
                            continue;
                        }
                        if self.eat_op(",") {
                            continue;
                        }
                        // The class list is parsed but not matched.
                        self.binary(0)?;
                    }
                    self.eat_kw("then");
                    let body = self.stmts(&["end", "rescue", "ensure", "else"])?;
                    rescues.push(crate::ast::Rescue { var, body });
                }
                "else" => else_body = self.stmts(&["end", "rescue", "ensure", "else"])?,
                _ => ensure = self.stmts(&["end", "rescue", "ensure", "else"])?,
            }
        }
        self.expect_kw("end", opened)?;
        if clauses {
            return Ok(vec![Node::new(
                Kind::Begin {
                    body,
                    rescues,
                    else_body,
                    ensure,
                },
                opened,
            )]);
        }
        Ok(body)
    }

    /// Parameters of a block (`close` = `|`), a `def` with parentheses
    /// (`close` = `)`), or a `def` without them (`close` = newline).
    fn params(&mut self, close: &str) -> R<Vec<Param>> {
        let mut params = Vec::new();
        loop {
            if close != "\n" {
                self.skip_nl();
            }
            if (close == "\n" && matches!(self.peek(), Tok::Nl | Tok::Op(";")))
                || self.eat_op(close)
            {
                break;
            }
            let line = self.line();
            let param = match self.advance() {
                Tok::Ident(name) => {
                    if self.eat_op("=") {
                        Param::Opt(name, self.ternary()?)
                    } else {
                        Param::Req(name)
                    }
                }
                Tok::Label(name) => {
                    if self.at_op(",") || self.at_op(close) || matches!(self.peek(), Tok::Nl) {
                        Param::Key(name, None)
                    } else {
                        Param::Key(name, Some(self.ternary()?))
                    }
                }
                Tok::Op("*") => match self.peek().clone() {
                    Tok::Ident(name) => {
                        self.advance();
                        Param::Rest(name)
                    }
                    _ => Param::Rest("*".into()),
                },
                Tok::Op("**") => match self.peek().clone() {
                    Tok::Ident(name) => {
                        self.advance();
                        Param::KeyRest(name)
                    }
                    _ => Param::KeyRest("**".into()),
                },
                Tok::Op("&") => match self.advance() {
                    Tok::Ident(name) => Param::Block(name),
                    other => {
                        return Err(Error::new(
                            ErrorKind::Syntax,
                            line,
                            format!("unexpected {} after `&` in parameters", describe(&other)),
                        ));
                    }
                },
                Tok::Op("(") => {
                    let mut names = Vec::new();
                    loop {
                        match self.advance() {
                            Tok::Ident(name) => names.push(name),
                            Tok::Op(",") => {}
                            Tok::Op(")") => break,
                            other => {
                                return Err(Error::new(
                                    ErrorKind::Syntax,
                                    line,
                                    format!(
                                        "unexpected {} in destructuring parameters",
                                        describe(&other)
                                    ),
                                ));
                            }
                        }
                    }
                    Param::Destructure(names)
                }
                other => {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        line,
                        format!("unexpected {} in parameters", describe(&other)),
                    ));
                }
            };
            match &param {
                Param::Req(n)
                | Param::Opt(n, _)
                | Param::Rest(n)
                | Param::Key(n, _)
                | Param::KeyRest(n)
                | Param::Block(n) => {
                    let n = n.clone();
                    self.declare(&n);
                }
                Param::Destructure(names) => {
                    for n in names.clone() {
                        self.declare(&n);
                    }
                }
            }
            params.push(param);
            if close == "|" && matches!(self.peek(), Tok::Op(";")) {
                // Block-local variables `|a; b|`.
                self.advance();
                while let Tok::Ident(name) = self.peek().clone() {
                    self.advance();
                    self.declare(&name);
                    self.eat_op(",");
                }
            }
            if !self.eat_op(",") {
                if close == "\n" {
                    break;
                }
                self.skip_nl();
                if !self.eat_op(close) {
                    return Err(self.unexpected(&format!("`,` or `{close}` in parameters")));
                }
                break;
            }
        }
        Ok(params)
    }

    fn str_node(&mut self, parts: Vec<StrPart>, line: usize) -> R<Node> {
        let mut nodes = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                StrPart::Lit(s) => nodes.push(Node::new(Kind::Str(s), line)),
                StrPart::Code(src, code_line) => {
                    let mut sub = Parser {
                        toks: lex(&src, code_line)?,
                        pos: 0,
                        scopes: self.scopes.clone(),
                        no_do: 0,
                        depth: self.depth,
                    };
                    let mut body = sub.stmts(&[])?;
                    if !matches!(sub.peek(), Tok::Eof) {
                        return Err(sub.unexpected("`}` to end the interpolation"));
                    }
                    let node = if body.len() == 1 {
                        body.pop().expect("one statement")
                    } else {
                        Node::new(Kind::Seq(body), code_line)
                    };
                    nodes.push(node);
                }
            }
        }
        Ok(match nodes.len() {
            0 => Node::new(Kind::Str(String::new()), line),
            1 if matches!(nodes[0].kind, Kind::Str(_)) => nodes.pop().expect("one part"),
            _ => Node::new(Kind::Interp(nodes), line),
        })
    }

    fn dsym(&mut self, parts: Vec<StrPart>, line: usize) -> R<Node> {
        let s = self.str_node(parts, line)?;
        Ok(match s.kind {
            Kind::Str(text) => Node::new(Kind::Sym(text), line),
            Kind::Interp(nodes) => Node::new(Kind::DSym(nodes), line),
            _ => unreachable!("str_node returns Str or Interp"),
        })
    }

    fn primary(&mut self) -> R<Node> {
        let line = self.line();
        let spaced = self.spaced();
        let tok = self.advance();
        let kind = match tok {
            Tok::Int(n) => Kind::Int(n),
            Tok::Float(f) => Kind::Float(f),
            Tok::Str(parts) => {
                let mut node = self.str_node(parts, line)?;
                // Adjacent literals concatenate: "a" "b".
                while let Tok::Str(more) = self.peek().clone() {
                    self.advance();
                    let next = self.str_node(more, line)?;
                    node = Node::new(Kind::Interp(vec![node, next]), line);
                }
                return Ok(node);
            }
            // `cmd` and %x(cmd): Kernel#` with the command text.
            Tok::XStr(parts) => {
                let text = self.str_node(parts, line)?;
                Kind::Call {
                    recv: None,
                    name: "`".into(),
                    args: vec![text],
                    block: None,
                    safe_nav: false,
                }
            }
            Tok::Sym(s) => Kind::Sym(s),
            Tok::DSym(parts) => return self.dsym(parts, line),
            Tok::Regex(parts) => {
                let s = self.str_node(parts, line)?;
                match s.kind {
                    Kind::Interp(nodes) => Kind::Regex(nodes),
                    other => Kind::Regex(vec![Node::new(other, line)]),
                }
            }
            Tok::DWords(words) => {
                let mut items = Vec::with_capacity(words.len());
                for parts in words {
                    items.push(self.str_node(parts, line)?);
                }
                Kind::Array(items)
            }
            Tok::Words(words) => Kind::Array(
                words
                    .into_iter()
                    .map(|w| Node::new(Kind::Str(w), line))
                    .collect(),
            ),
            Tok::Symbols(words) => Kind::Array(
                words
                    .into_iter()
                    .map(|w| Node::new(Kind::Sym(w), line))
                    .collect(),
            ),
            Tok::IVar(name) => Kind::IVar(name),
            // A formula file is evaluated alone, so its globals live with its
            // instance variables. Special globals (`$1`, `$?`, `$~`) stay unsupported.
            Tok::GVar(name)
                if (name[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && name[1..]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_'))
                    || name == "$~"
                    || (name.len() == 2 && name.as_bytes()[1].is_ascii_digit()) =>
            {
                // `$~` and `$1`..`$9` are set by every regex match.
                Kind::IVar(name)
            }
            Tok::GVar(name) => Kind::Unsupported(format!("global variable `{name}`")),
            Tok::Ident(name) => {
                if self.is_local(&name) && !(self.at_op("(") && !self.spaced()) {
                    Kind::Var(name)
                } else {
                    return self.call_rest(None, name, line, false);
                }
            }
            Tok::Const(name) => {
                if self.at_op("(") && !self.spaced() {
                    return self.call_rest(None, name, line, false);
                }
                Kind::Const { scope: None, name }
            }
            Tok::Op("::") => match self.advance() {
                Tok::Const(name) => Kind::Const { scope: None, name },
                other => {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        line,
                        format!("unexpected {} after `::`", describe(&other)),
                    ));
                }
            },
            Tok::Op("(") => {
                let saved = self.no_do;
                self.no_do = 0;
                let body = self.stmts(&[")"]);
                self.no_do = saved;
                let mut body = body?;
                self.expect_op(")")?;
                match body.len() {
                    0 => Kind::Nil,
                    1 => return Ok(body.pop().expect("one statement")),
                    _ => Kind::Seq(body),
                }
            }
            Tok::Op("[") => {
                let mut items = self.arg_list(Some("]"))?;
                if let Some(Node {
                    kind: Kind::Hash { braces, .. },
                    ..
                }) = items.last_mut()
                {
                    *braces = true;
                }
                Kind::Array(items)
            }
            Tok::Op("{") => self.hash_literal(line)?,
            Tok::Op("->") => {
                self.scopes.push((Vec::new(), false));
                let r = (|| {
                    if self.eat_op("(") {
                        self.params(")")?;
                    } else {
                        while let Tok::Ident(name) = self.peek().clone() {
                            self.advance();
                            self.declare(&name);
                            self.eat_op(",");
                        }
                    }
                    if self.block_opt()?.is_none() {
                        return Err(self.unexpected("a `{ ... }` or `do ... end` lambda body"));
                    }
                    Ok(())
                })();
                self.scopes.pop();
                r?;
                Kind::Unsupported("lambdas (`->`)".into())
            }
            Tok::Op(op @ (".." | "...")) => Kind::Range {
                lo: None,
                hi: Some(Box::new(self.binary(0)?)),
                exclusive: op == "...",
            },
            Tok::Kw(kw) => return self.keyword(kw, line, spaced),
            Tok::Label(name) => {
                return Err(Error::new(
                    ErrorKind::Syntax,
                    line,
                    format!("unexpected `{name}:`; a hash key needs braces or a method call"),
                ));
            }
            other => {
                // Put the token back for the error message.
                self.pos -= usize::from(self.pos > 0 && !matches!(other, Tok::Eof));
                self.toks[self.pos].tok = other;
                return Err(self.unexpected("an expression"));
            }
        };
        Ok(Node::new(kind, line))
    }

    fn hash_literal(&mut self, line: usize) -> R<Kind> {
        let saved = self.no_do;
        self.no_do = 0;
        let mut pairs = Vec::new();
        loop {
            self.skip_nl();
            if self.eat_op("}") {
                break;
            }
            let kline = self.line();
            match self.peek().clone() {
                Tok::Label(k) => {
                    self.advance();
                    self.skip_nl();
                    pairs.push((Node::new(Kind::Sym(k), kline), self.expr()?));
                }
                Tok::StrLabel(parts) => {
                    self.advance();
                    self.skip_nl();
                    let key = self.dsym(parts, kline)?;
                    pairs.push((key, self.expr()?));
                }
                Tok::Op("**") => {
                    self.advance();
                    let e = self.expr()?;
                    pairs.push((
                        Node::new(Kind::DoubleSplat(Box::new(e)), kline),
                        Node::new(Kind::Nil, kline),
                    ));
                }
                _ => {
                    let k = self.expr()?;
                    self.skip_nl();
                    self.expect_op("=>")?;
                    self.skip_nl();
                    pairs.push((k, self.expr()?));
                }
            }
            self.skip_nl();
            if self.eat_op(",") {
                continue;
            }
            self.skip_nl();
            self.expect_op("}")?;
            break;
        }
        self.no_do = saved;
        let _ = line;
        Ok(Kind::Hash {
            pairs,
            braces: true,
        })
    }

    fn keyword(&mut self, kw: &'static str, line: usize, _spaced: bool) -> R<Node> {
        let kind = match kw {
            "nil" => Kind::Nil,
            "true" => Kind::True,
            "false" => Kind::False,
            "self" => Kind::SelfRef,
            "if" | "unless" => return self.if_rest(kw == "unless", line),
            "while" | "until" => {
                self.no_do += 1;
                let cond = self.expr_stmt();
                self.no_do -= 1;
                let cond = cond?;
                self.eat_kw("do");
                let body = self.stmts(&["end"])?;
                self.expect_kw("end", line)?;
                Kind::While {
                    cond: Box::new(cond),
                    body,
                    until: kw == "until",
                }
            }
            "case" => return self.case_rest(line),
            "def" => return self.def_rest(line),
            "class" => {
                if self.eat_op("<<") {
                    self.expr()?;
                    self.scopes.push((Vec::new(), true));
                    let r = self.stmts(&["end"]);
                    self.scopes.pop();
                    let body = r?;
                    self.expect_kw("end", line)?;
                    return Ok(Node::new(Kind::SClass(body), line));
                }
                let mut name = match self.advance() {
                    Tok::Const(n) => n,
                    other => {
                        return Err(Error::new(
                            ErrorKind::Syntax,
                            line,
                            format!(
                                "unexpected {} after `class`; expected a class name",
                                describe(&other)
                            ),
                        ));
                    }
                };
                while self.eat_op("::") {
                    if let Tok::Const(n) = self.advance() {
                        name = format!("{name}::{n}");
                    }
                }
                let superclass = if self.eat_op("<") {
                    Some(Box::new(self.expr()?))
                } else {
                    None
                };
                self.scopes.push((Vec::new(), true));
                let body = self.stmts(&["end"]);
                self.scopes.pop();
                let body = body?;
                self.expect_kw("end", line)?;
                Kind::Class {
                    name,
                    superclass,
                    body,
                }
            }
            "module" => {
                let mut name = match self.advance() {
                    Tok::Const(n) => n,
                    _ => String::new(),
                };
                while self.eat_op("::") {
                    if let Tok::Const(n) = self.advance() {
                        name = n;
                    }
                }
                self.scopes.push((Vec::new(), true));
                let body = self.stmts(&["end"]);
                self.scopes.pop();
                let body = body?;
                self.expect_kw("end", line)?;
                Kind::Module { name, body }
            }
            "begin" => {
                let body = self.body_with_rescue(line)?;
                Kind::Seq(body)
            }
            "return" | "next" | "break" => {
                let value = if matches!(
                    self.peek(),
                    Tok::Nl
                        | Tok::Op(";")
                        | Tok::Op("}")
                        | Tok::Op(")")
                        | Tok::Eof
                        | Tok::Kw("end" | "if" | "unless" | "while" | "until")
                ) {
                    None
                } else {
                    let first = self.expr()?;
                    if self.at_op(",") {
                        let mut items = vec![first];
                        while self.eat_op(",") {
                            self.skip_nl();
                            items.push(self.expr()?);
                        }
                        Some(Box::new(Node::new(Kind::Array(items), line)))
                    } else {
                        Some(Box::new(first))
                    }
                };
                match kw {
                    "return" => Kind::Return(value),
                    "next" => Kind::Next(value),
                    _ => Kind::Break(value),
                }
            }
            // `super` is a call the interpreter sends to the overridden method.
            "super" => return self.call_rest(None, kw.to_string(), line, false),
            "yield" => {
                self.call_rest(None, kw.to_string(), line, false)?;
                Kind::Unsupported(format!("`{kw}`"))
            }
            "for" => {
                while !self.at_kw("in") && !matches!(self.peek(), Tok::Eof | Tok::Nl) {
                    if let Tok::Ident(name) = self.advance() {
                        self.declare(&name);
                    }
                }
                self.expect_kw("in", line)?;
                self.no_do += 1;
                let iter = self.expr_stmt();
                self.no_do -= 1;
                iter?;
                self.eat_kw("do");
                self.stmts(&["end"])?;
                self.expect_kw("end", line)?;
                Kind::Unsupported("`for` loops".into())
            }
            "alias" | "undef" | "redo" | "retry" => {
                while !matches!(self.peek(), Tok::Nl | Tok::Op(";") | Tok::Eof) {
                    self.advance();
                }
                Kind::Unsupported(format!("`{kw}`"))
            }
            "__FILE__" => Kind::Magic("__FILE__"),
            "__dir__" => Kind::Magic("__dir__"),
            "__LINE__" => Kind::Int(line as i64),
            "__method__" => Kind::Unsupported(format!("`{kw}`")),
            "not" => {
                let e = self.expr()?;
                Kind::Not(Box::new(e))
            }
            _ => {
                self.pos -= 1;
                self.toks[self.pos].tok = Tok::Kw(kw);
                return Err(self.unexpected("an expression"));
            }
        };
        Ok(Node::new(kind, line))
    }

    fn if_rest(&mut self, negate: bool, line: usize) -> R<Node> {
        let mut cond = self.expr_stmt()?;
        if negate {
            cond = Node::new(Kind::Not(Box::new(cond)), line);
        }
        self.eat_kw("then");
        let then = self.stmts(&["elsif", "else", "end"])?;
        let cline = self.line();
        let els = if self.eat_kw("elsif") {
            vec![self.if_rest(false, cline)?]
        } else if self.eat_kw("else") {
            let els = self.stmts(&["end"])?;
            self.expect_kw("end", line)?;
            els
        } else {
            self.expect_kw("end", line)?;
            Vec::new()
        };
        Ok(Node::new(
            Kind::If {
                cond: Box::new(cond),
                then,
                els,
            },
            line,
        ))
    }

    fn case_rest(&mut self, line: usize) -> R<Node> {
        let subject = if matches!(self.peek(), Tok::Nl) {
            None
        } else {
            Some(Box::new(self.expr_stmt()?))
        };
        self.skip_nl();
        let mut whens = Vec::new();
        let mut els = Vec::new();
        if self.at_kw("in") {
            return Err(Error::new(
                ErrorKind::Unsupported,
                line,
                "`case ... in` pattern matching is not supported by ferment's Ruby subset (supported: `case ... when`). This version of ferment cannot install it yet; update with `fm self-update`, or report the construct".to_string(),
            ));
        }
        while self.eat_kw("when") {
            let mut values = Vec::new();
            loop {
                let vline = self.line();
                if self.eat_op("*") {
                    let e = self.ternary()?;
                    values.push(Node::new(Kind::Splat(Box::new(e)), vline));
                } else {
                    values.push(self.ternary()?);
                }
                if !self.eat_op(",") {
                    break;
                }
                self.skip_nl();
            }
            self.eat_kw("then");
            let body = self.stmts(&["when", "else", "end"])?;
            whens.push((values, body));
        }
        if self.eat_kw("else") {
            els = self.stmts(&["end"])?;
        }
        self.expect_kw("end", line)?;
        Ok(Node::new(
            Kind::Case {
                subject,
                whens,
                els,
            },
            line,
        ))
    }

    fn def_rest(&mut self, line: usize) -> R<Node> {
        let mut name = match self.advance() {
            Tok::Ident(n) | Tok::Const(n) => n,
            Tok::Kw("self") if self.at_op(".") => {
                self.advance();
                match self.advance() {
                    Tok::Ident(n) | Tok::Const(n) => format!("self.{n}"),
                    Tok::Kw(k) => format!("self.{k}"),
                    other => {
                        return Err(Error::new(
                            ErrorKind::Syntax,
                            line,
                            format!("unexpected {} after `def self.`", describe(&other)),
                        ));
                    }
                }
            }
            Tok::Kw(k) => k.to_string(),
            Tok::Op(o) => o.to_string(),
            Tok::Label(n) => {
                // `def foo(a):` never happens; `def a:` is not Ruby.
                return Err(Error::new(
                    ErrorKind::Syntax,
                    line,
                    format!("unexpected `{n}:` after `def`"),
                ));
            }
            other => {
                return Err(Error::new(
                    ErrorKind::Syntax,
                    line,
                    format!(
                        "unexpected {} after `def`; expected a method name",
                        describe(&other)
                    ),
                ));
            }
        };
        if self.at_op("=") && !self.spaced() && matches!(self.peek_at(1), Tok::Op("(")) {
            self.advance();
            name.push('=');
        }
        self.scopes.push((Vec::new(), true));
        let r = self.def_body(line);
        self.scopes.pop();
        let (params, body) = r?;
        Ok(Node::new(Kind::Def { name, params, body }, line))
    }

    fn def_body(&mut self, line: usize) -> R<(Vec<Param>, Vec<Node>)> {
        let params = if self.eat_op("(") {
            self.params(")")?
        } else if matches!(self.peek(), Tok::Nl | Tok::Op(";") | Tok::Op("=")) {
            Vec::new()
        } else {
            self.params("\n")?
        };
        if self.eat_op("=") {
            self.skip_nl();
            return Ok((params, vec![self.stmt()?]));
        }
        let body = self.body_with_rescue(line)?;
        Ok((params, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_calls_hashes_and_blocks() {
        let src = r#"
depends_on "x" => :build
bin.install "a", "b"
pkgshare.install(*left) unless left.empty?
uninstall script:  {
            executable: "uninstall.tool",
            input:      ["Yes"],
          },
          pkgutil: "com.x"
BINARY_ALIASES[target_triple.to_sym].each do |source, dests|
  dests.each do |dest|
    bin.install_symlink bin/source.to_s => dest
  end
end
x = Hardware::CPU.arm? ? "a" : "b"
"#;
        let body = parse(src).unwrap();
        assert_eq!(body.len(), 6);
        let Kind::Call { name, args, .. } = &body[0].kind else {
            panic!()
        };
        assert_eq!(name, "depends_on");
        assert!(matches!(args[0].kind, Kind::Hash { braces: false, .. }));
        let Kind::If { els, .. } = &body[2].kind else {
            panic!("{:?}", body[2])
        };
        assert_eq!(els.len(), 1);
        let Kind::Call { block, .. } = &body[4].kind else {
            panic!()
        };
        assert!(block.is_some());
        assert!(matches!(body[5].kind, Kind::Assign { .. }));
    }

    #[test]
    fn multi_line_command_with_block_argument() {
        let src = "(bin/\"cww-app\").write_env_script libexec/\"cww-app\",\n  LD_LIBRARY_PATH: audio.map { |name| Formula[name].opt_lib }.join(\":\")\n";
        let body = parse(src).unwrap();
        let Kind::Call { name, args, .. } = &body[0].kind else {
            panic!()
        };
        assert_eq!(name, "write_env_script");
        assert_eq!(args.len(), 2);
    }

    #[test]
    fn heredoc_with_modifier_and_def_semicolon() {
        let src = "caveats <<~EOS if ::Version.new(version) <= ::Version.new(\"0.6.0\")\n  hi\nEOS\ndef plist; <<~EOS\n  x #{var}\nEOS\nend\n";
        let body = parse(src).unwrap();
        assert!(matches!(body[0].kind, Kind::If { .. }));
        assert!(matches!(body[1].kind, Kind::Def { .. }));
    }

    #[test]
    fn syntax_error_names_line() {
        let err = parse("class A\n  def x\n").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Syntax);
        assert!(err.to_string().contains("expected `end`"), "{err}");
    }
}
