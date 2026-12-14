//! Syntax tree for the Ruby subset. Binary operators are method calls, as in
//! Ruby (`a + b` is `a.+(b)`).

#[derive(Debug)]
pub(crate) struct Node {
    pub kind: Kind,
    pub line: usize,
}

#[derive(Debug)]
pub(crate) enum Kind {
    Nil,
    True,
    False,
    SelfRef,
    Int(i64),
    Float(f64),
    Str(String),
    /// String with interpolation; parts are `Str` nodes or expressions.
    Interp(Vec<Node>),
    Sym(String),
    DSym(Vec<Node>),
    /// Regex literal; the pattern parts are kept as text.
    Regex(Vec<Node>),
    Array(Vec<Node>),
    /// `{ k => v }`; `braces` is false for trailing keyword arguments.
    Hash {
        pairs: Vec<(Node, Node)>,
        braces: bool,
    },
    /// Local variable read.
    Var(String),
    IVar(String),
    /// `Name`, `Scope::Name` or `::Name`.
    Const {
        scope: Option<Box<Node>>,
        name: String,
    },
    Call {
        recv: Option<Box<Node>>,
        name: String,
        args: Vec<Node>,
        block: Option<Box<Block>>,
        safe_nav: bool,
    },
    /// `*x` in arguments or array literals.
    Splat(Box<Node>),
    /// `**x` in arguments.
    DoubleSplat(Box<Node>),
    /// `&blk` in arguments.
    BlockPass(Box<Node>),
    Assign {
        name: String,
        value: Box<Node>,
    },
    IVarAssign {
        name: String,
        value: Box<Node>,
    },
    ConstAssign {
        name: String,
        value: Box<Node>,
    },
    IndexAssign {
        recv: Box<Node>,
        args: Vec<Node>,
        value: Box<Node>,
    },
    AttrAssign {
        recv: Box<Node>,
        name: String,
        value: Box<Node>,
    },
    /// `a, *b, c = value`: `splat` is the index of the `*` target.
    MultiAssign {
        targets: Vec<String>,
        splat: Option<usize>,
        value: Box<Node>,
    },
    /// `target op= value`, including `||=` and `&&=`.
    OpAssign {
        target: Box<Node>,
        op: String,
        value: Box<Node>,
    },
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Not(Box<Node>),
    If {
        cond: Box<Node>,
        then: Vec<Node>,
        els: Vec<Node>,
    },
    Case {
        subject: Option<Box<Node>>,
        whens: Vec<(Vec<Node>, Vec<Node>)>,
        els: Vec<Node>,
    },
    While {
        cond: Box<Node>,
        body: Vec<Node>,
        until: bool,
    },
    Def {
        name: String,
        params: Vec<Param>,
        body: Vec<Node>,
    },
    Class {
        name: String,
        superclass: Option<Box<Node>>,
        body: Vec<Node>,
    },
    /// `begin ... rescue ... else ... ensure ... end` (and `def` bodies,
    /// blocks and the `x rescue y` modifier).
    Begin {
        body: Vec<Node>,
        rescues: Vec<Rescue>,
        else_body: Vec<Node>,
        ensure: Vec<Node>,
    },
    /// `defined?(expr)`.
    Defined(Box<Node>),
    /// `a..b`, `a...b`, `a..` and `..b`.
    Range {
        lo: Option<Box<Node>>,
        hi: Option<Box<Node>>,
        exclusive: bool,
    },
    /// `module Name ... end`.
    Module {
        name: String,
        body: Vec<Node>,
    },
    /// `class << self ... end`: class methods.
    SClass(Vec<Node>),
    /// `__dir__` or `__FILE__`.
    Magic(&'static str),
    Return(Option<Box<Node>>),
    Next(Option<Box<Node>>),
    Break(Option<Box<Node>>),
    Seq(Vec<Node>),
    /// A construct the parser understood but the evaluator does not run.
    Unsupported(String),
}

#[derive(Debug)]
pub(crate) struct Block {
    pub params: Vec<Param>,
    pub body: Vec<Node>,
    pub line: usize,
}

#[derive(Debug)]
pub(crate) enum Param {
    Req(String),
    Opt(String, Node),
    Rest(String),
    Key(String, Option<Node>),
    KeyRest(String),
    Block(String),
    /// `|(a, b)|` destructuring in block parameters.
    Destructure(Vec<String>),
}

impl Node {
    pub(crate) fn new(kind: Kind, line: usize) -> Self {
        Node { kind, line }
    }
}

/// One `rescue Class, Other => var` clause. Every clause rescues any error:
/// the interpreter's errors carry no Ruby class to match.
#[derive(Debug)]
pub(crate) struct Rescue {
    pub var: Option<String>,
    pub body: Vec<Node>,
}
