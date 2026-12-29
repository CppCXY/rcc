use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Void,
    Int,
    Char,
    Pointer(Box<Type>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub result: Type,
    pub parameters: Vec<Type>,
    pub variadic: bool,
}

#[derive(Clone, Debug)]
pub struct Declaration {
    pub signature: Signature,
    pub is_static: bool,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub parameters: Vec<String>,
    pub body: Vec<Statement>,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct Program {
    pub declarations: BTreeMap<String, Declaration>,
    pub functions: Vec<Function>,
}

#[derive(Clone, Debug)]
pub enum Statement {
    Variable {
        name: String,
        initializer: Expr,
        offset: usize,
    },
    Expression(Expr),
    Return {
        value: Option<Expr>,
        offset: usize,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum UnaryOp {
    Plus,
    Negate,
}

#[derive(Clone, Copy, Debug)]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Integer(i32),
    String(Vec<u8>),
    Variable(String),
    Call {
        name: String,
        arguments: Vec<Expr>,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub offset: usize,
}
