pub use crate::lower::builder_types::{Type, TypeTable};

pub type LocalId = usize;
pub type GlobalId = usize;
pub type FunctionId = usize;

#[derive(Clone, Debug)]
pub struct Program {
    pub types: TypeTable,
    pub globals: Vec<Global>,
    pub functions: Vec<Function>,
    pub locals: Vec<Local>,
}

#[derive(Clone, Debug)]
pub struct Local {
    pub name: String,
    pub ty: Type,
    pub storage: LocalStorage,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalStorage {
    Stack,
    Global(GlobalId),
}

#[derive(Clone, Debug)]
pub struct Global {
    pub name: String,
    pub ty: Type,
    pub is_static: bool,
    /// `false` for an `extern` declaration that was never defined in this unit.
    pub defined: bool,
    pub init: Option<GlobalInit>,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct GlobalInit {
    pub bytes: Vec<u8>,
    pub relocations: Vec<GlobalReloc>,
}

#[derive(Clone, Debug)]
pub struct GlobalReloc {
    pub offset: usize,
    pub target: RelocTarget,
    pub addend: i64,
}

#[derive(Clone, Debug)]
#[derive(PartialEq, Eq)]
pub enum RelocTarget {
    Global(GlobalId),
    Function(FunctionId),
    String(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    /// Always `Type::Function`.
    pub ty: Type,
    pub parameters: Vec<LocalId>,
    pub body: Option<Stmt>,
    pub is_static: bool,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct Initializer {
    pub size: usize,
    pub ops: Vec<InitOp>,
}

#[derive(Clone, Debug)]
pub enum InitOp {
    Store {
        offset: usize,
        ty: Type,
        value: Expr,
    },
    Copy {
        offset: usize,
        ty: Type,
        value: Expr,
    },
    Bytes {
        offset: usize,
        bytes: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Block(Vec<Stmt>),
    Decl(Vec<(LocalId, Option<Initializer>)>),
    Expr(Expr),
    If {
        condition: Expr,
        then_branch: Box<Stmt>,
        else_branch: Option<Box<Stmt>>,
    },
    While {
        condition: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        condition: Expr,
    },
    For {
        init: Option<Box<Stmt>>,
        condition: Option<Expr>,
        step: Option<Expr>,
        body: Box<Stmt>,
    },
    Switch {
        value: Expr,
        cases: Vec<(i64, String)>,
        default: Option<String>,
        body: Box<Stmt>,
    },
    Label(String),
    Goto(String),
    Break,
    Continue,
    Return(Option<Expr>),
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Negate,
    LogicalNot,
    BitNot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    ShiftLeft,
    ShiftRight,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Equal,
    NotEqual,
    BitAnd,
    BitOr,
    BitXor,
    LogicalAnd,
    LogicalOr,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i128),
    Float(f64),
    Local(LocalId),
    Global(GlobalId),
    Function(FunctionId),
    String(Vec<u8>),
    Decay(Box<Expr>),
    Deref(Box<Expr>),
    Member {
        base: Box<Expr>,
        offset: usize,
    },
    AddressOf(Box<Expr>),
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        arguments: Vec<Expr>,
    },
    Cast(Box<Expr>),
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Assign {
        op: Option<BinaryOp>,
        /// Arithmetic type used to perform a compound assignment's operation.
        op_ty: Type,
        target: Box<Expr>,
        value: Box<Expr>,
    },
    Conditional {
        condition: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Comma(Vec<Expr>),
    IncDec {
        target: Box<Expr>,
        delta: i32,
        prefix: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: Type,
    pub offset: usize,
}
