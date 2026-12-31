//! Flat, arena-indexed High-level IR.
//!
//! Expressions, statements and types live in contiguous vectors on `Program`. Recursive
//! edges are 32-bit IDs instead of `Box` pointers, which keeps allocation local, makes
//! cloning and teardown shallow, and gives the code generator a cache-friendly layout for
//! large translation units.

pub mod types;

use std::collections::HashMap;

use self::types::{TypeId, TypeTable};

pub type LocalId = usize;
pub type GlobalId = usize;
pub type FunctionId = usize;
pub type ExprId = u32;
pub type StmtId = u32;

#[derive(Clone, Debug)]
pub struct Program {
    pub types: TypeTable,
    pub globals: Vec<Global>,
    pub functions: Vec<Function>,
    pub locals: Vec<Local>,
    pub exprs: Vec<Expr>,
    pub stmts: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub struct Local {
    pub name: String,
    pub ty: TypeId,
    pub storage: LocalStorage,
    pub offset: usize,
    pub align: Option<usize>,
    pub vla: Option<VlaInfo>,
}

#[derive(Clone, Debug)]
pub struct VlaInfo {
    /// Innermost element type of the variable-length array.
    pub element: TypeId,
    /// Dimensions from outermost to innermost. Constant dimensions carry no
    /// runtime length local.
    pub dimensions: Vec<VlaDimension>,
    /// Evaluation of the total object size, in bytes.
    pub size_expression: ExprId,
    /// Hidden local receiving the total object size.
    pub size_local: LocalId,
    /// A prepared call to `malloc` with the size local as its argument.
    pub allocate_call: ExprId,
    /// A prepared call to `free` with this array's base pointer.
    pub free_call: ExprId,
}

#[derive(Clone, Debug)]
pub enum VlaDimension {
    Constant(usize),
    Variable { local: LocalId, expression: ExprId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalStorage {
    Stack,
    Global(GlobalId),
}

#[derive(Clone, Debug)]
pub struct Global {
    pub name: String,
    pub ty: TypeId,
    pub is_static: bool,
    pub is_thread_local: bool,
    pub align: Option<usize>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelocTarget {
    Global(GlobalId),
    Function(FunctionId),
    String(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    /// Always a `TypeKind::Function` in the arena.
    pub ty: TypeId,
    pub parameters: Vec<LocalId>,
    /// Stable identifier for each user label. GNU label-address expressions
    /// use these globally unique identifiers as pointer-sized values, and
    /// computed gotos dispatch on them relative to `label_base`.
    pub label_ids: HashMap<String, u64>,
    pub label_base: u64,
    pub body: Option<StmtId>,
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
        ty: TypeId,
        value: ExprId,
    },
    Copy {
        offset: usize,
        ty: TypeId,
        value: ExprId,
    },
    BitField {
        offset: usize,
        ty: TypeId,
        bit_offset: u32,
        bit_width: u32,
        value: ExprId,
    },
    Bytes {
        offset: usize,
        bytes: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    #[allow(dead_code)]
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    Block(Vec<StmtId>),
    Decl(Vec<(LocalId, Option<Initializer>)>),
    Expr(ExprId),
    If {
        condition: ExprId,
        then_branch: StmtId,
        else_branch: Option<StmtId>,
    },
    While {
        condition: ExprId,
        body: StmtId,
    },
    DoWhile {
        body: StmtId,
        condition: ExprId,
    },
    For {
        init: Option<StmtId>,
        condition: Option<ExprId>,
        step: Option<ExprId>,
        body: StmtId,
    },
    Switch {
        value: ExprId,
        cases: Vec<(i64, String)>,
        default: Option<String>,
        body: StmtId,
    },
    Label(String),
    Goto(String),
    ComputedGoto(ExprId),
    Break,
    Continue,
    Return(Option<ExprId>),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicBuiltinOp {
    Load,
    Store,
    Exchange,
    CompareExchange,
    /// One-shot compare-and-swap returning a Boolean without updating an
    /// expected-value object.
    CompareSwapBool,
    /// One-shot compare-and-swap returning the observed old value.
    CompareSwapValue,
    FetchAdd,
    FetchSub,
    FetchAnd,
    FetchOr,
    FetchXor,
    FetchNand,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: TypeId,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i128),
    Float(f64),
    Local(LocalId),
    Global(GlobalId),
    Function(FunctionId),
    String(Vec<u8>),
    LabelAddress(u64),
    /// Mark an expression as a non-lvalue value without changing its type.
    Rvalue(ExprId),
    Decay(ExprId),
    Deref(ExprId),
    Member {
        base: ExprId,
        offset: usize,
        bit_field: Option<types::BitField>,
    },
    AddressOf(ExprId),
    Index {
        base: ExprId,
        index: ExprId,
    },
    Call {
        callee: ExprId,
        arguments: Vec<ExprId>,
    },
    Cast(ExprId),
    Unary {
        op: UnaryOp,
        operand: ExprId,
    },
    Binary {
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
    },
    Assign {
        op: Option<BinaryOp>,
        op_ty: TypeId,
        target: ExprId,
        value: ExprId,
    },
    Conditional {
        condition: ExprId,
        then_expr: ExprId,
        else_expr: ExprId,
    },
    Comma(Vec<ExprId>),
    IncDec {
        target: ExprId,
        delta: i32,
        prefix: bool,
    },
    /// An operation on an atomic object reached through a pointer. The result
    /// type is the expression's `ty`; `value_ty` is the scalar object type at
    /// the pointer. Compare-exchange also receives a pointer to the expected
    /// value and updates it on failure.
    Atomic {
        op: AtomicBuiltinOp,
        value_ty: TypeId,
        pointer: ExprId,
        value: Option<ExprId>,
        expected: Option<ExprId>,
    },
    /// A memory fence. Signal fences only restrict compiler reordering;
    /// thread fences also emit hardware ordering.
    AtomicFence {
        signal: bool,
    },
    /// `__atomic_is_lock_free`: evaluate the size and pointer once and test
    /// whether an atomic of that size is supported without a library call.
    AtomicLockFree {
        size: ExprId,
        pointer: ExprId,
    },
    /// A GNU statement expression. `block` evaluates the statements and
    /// stores the final value, if any, in the temporary named by `value`.
    StmtExpr {
        block: StmtId,
        value: Option<ExprId>,
    },
    /// Initialize a va_list object from the current variadic function frame.
    /// `list` is the address of the va_list object.
    VaStart {
        list: ExprId,
    },
    /// Consume the next variadic argument. The expression type is the
    /// requested argument type; `list` is the address of the va_list object.
    VaArg {
        list: ExprId,
    },
    VaEnd {
        list: ExprId,
    },
    VaCopy {
        destination: ExprId,
        source: ExprId,
    },
}

impl Program {
    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id as usize]
    }

    pub fn stmt(&self, id: StmtId) -> &Stmt {
        &self.stmts[id as usize]
    }
}
