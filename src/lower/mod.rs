//! Direct lowering from the C syntax tree into the arena HIR.
//!
//! Every persistent node is written straight into `ir::Program`; types are interned
//! `TypeId`s, expressions are `ExprId`s and statements are `StmtId`s. There is no
//! intermediate recursive HIR or flattening pass.

mod decl;
mod expr;
mod init;
mod stmt;
mod support;
mod vla;

use std::collections::HashMap;

use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode};

use crate::frontend::Frontend;
use crate::ir::types::{Qualifiers, RecordId, TypeId};
use crate::ir::{
    self, Expr, ExprId, ExprKind, FunctionId, GlobalId, LocalId, LocalStorage, RelocTarget, Stmt,
    StmtId, StmtKind,
};
use crate::platform::Platform;

pub fn lower(frontend: &Frontend, platform: &dyn Platform) -> Result<ir::Program, String> {
    let mut lowerer = Lowerer {
        frontend,
        platform,
        program: ir::Program {
            types: ir::types::TypeTable::new(platform.target().data_model()),
            globals: Vec::new(),
            functions: Vec::new(),
            locals: Vec::new(),
            exprs: Vec::new(),
            stmts: Vec::new(),
        },
        scopes: vec![Scope::default()],
        symbols: HashMap::new(),
        system_functions: HashMap::new(),
        system_variables: HashMap::new(),
        current: None,
        switch_stack: Vec::new(),
        static_counter: 0,
        label_counter: 0,
        label_value_counter: 0,
        user_functions: Vec::new(),
        pending_atomic: false,
        pending_thread_local: false,
        pending_align: None,
        stmt_expr_counter: 0,
    };
    lowerer.run()?;
    Ok(lowerer.program)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Symbol {
    Global(GlobalId),
    Function(FunctionId),
}

#[derive(Clone, Default)]
pub(super) struct Scope {
    pub(super) vars: HashMap<String, LocalId>,
    pub(super) typedefs: HashMap<String, TypeId>,
    pub(super) tags: HashMap<String, RecordId>,
    pub(super) constants: HashMap<String, i128>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct StorageSpec {
    pub(super) is_typedef: bool,
    pub(super) is_static: bool,
    pub(super) is_extern: bool,
    pub(super) is_thread_local: bool,
    /// GNU `__auto_type`, whose type is deduced from each initializer.
    pub(super) is_auto: bool,
    pub(super) align: Option<usize>,
    pub(super) qualifiers: Qualifiers,
}

pub(super) struct FunctionState {
    pub(super) function: FunctionId,
    pub(super) result: TypeId,
    pub(super) labels: HashMap<String, usize>,
    pub(super) label_ids: HashMap<String, u64>,
    pub(super) label_references: Vec<(String, usize)>,
    pub(super) next_label_id: u64,
    pub(super) gotos: Vec<(String, usize)>,
    pub(super) loop_depth: usize,
    pub(super) switch_depth: usize,
}

#[derive(Default)]
pub(super) struct SwitchContext {
    pub(super) cases: Vec<(i64, String)>,
    pub(super) default: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct ConstAddress {
    pub(super) target: RelocTarget,
    pub(super) addend: i64,
}

#[derive(Clone, Debug)]
pub(super) enum ConstValue {
    Int(i128),
    Float(f64),
    Address(ConstAddress),
}

pub(super) struct Lowerer<'a> {
    pub(super) frontend: &'a Frontend,
    pub(super) platform: &'a dyn Platform,
    pub(super) program: ir::Program,
    pub(super) scopes: Vec<Scope>,
    pub(super) symbols: HashMap<String, Symbol>,
    pub(super) system_functions: HashMap<String, TypeId>,
    pub(super) system_variables: HashMap<String, TypeId>,
    pub(super) current: Option<FunctionState>,
    pub(super) switch_stack: Vec<SwitchContext>,
    pub(super) static_counter: usize,
    pub(super) label_counter: usize,
    pub(super) label_value_counter: u64,
    pub(super) user_functions: Vec<(String, usize)>,
    pub(super) pending_atomic: bool,
    pub(super) pending_thread_local: bool,
    pub(super) pending_align: Option<usize>,
    pub(super) stmt_expr_counter: usize,
}

impl Lowerer<'_> {
    pub(super) fn error(&self, node: &CppSyntaxNode, message: impl AsRef<str>) -> String {
        self.frontend.error(offset(node), message)
    }

    pub(super) fn add_expr(&mut self, kind: ExprKind, ty: TypeId, offset: usize) -> ExprId {
        let id = self.program.exprs.len() as ExprId;
        self.program.exprs.push(Expr { kind, ty, offset });
        id
    }

    pub(super) fn add_stmt(&mut self, kind: StmtKind, offset: usize) -> StmtId {
        let id = self.program.stmts.len() as StmtId;
        self.program.stmts.push(Stmt { kind, offset });
        id
    }

    pub(super) fn ty_of(&self, expression: ExprId) -> TypeId {
        self.program.expr(expression).ty
    }

    pub(super) fn expr_offset(&self, expression: ExprId) -> usize {
        self.program.expr(expression).offset
    }

    pub(super) fn decay_type(&mut self, ty: TypeId) -> Option<TypeId> {
        match self.program.types.kind(ty).clone() {
            ir::types::TypeKind::Array(element, _) => Some(self.program.types.pointer_to(element)),
            ir::types::TypeKind::Function(_) => Some(self.program.types.pointer_to(ty)),
            _ => None,
        }
    }

    pub(super) fn rvalue(&mut self, expression: ExprId) -> ExprId {
        let ty = self.ty_of(expression);
        let Some(decayed) = self.decay_type(ty) else {
            return expression;
        };
        let offset = self.expr_offset(expression);
        self.add_expr(ExprKind::Decay(expression), decayed, offset)
    }

    pub(super) fn cast(&mut self, expression: ExprId, target: TypeId, offset: usize) -> ExprId {
        if self
            .program
            .types
            .same_unqualified(self.ty_of(expression), target)
        {
            return expression;
        }
        self.add_expr(ExprKind::Cast(expression), target, offset)
    }

    pub(super) fn void_ty(&self) -> TypeId {
        self.program.types.void()
    }

    /// The standard `atomic_flag` representation used by GCC's header is an
    /// atomic record with a single one-byte `__val` field. Record atomics are
    /// otherwise unsupported; accepting this exact shape lets the header's
    /// flag builtins work without silently treating general atomic records as
    /// ordinary aggregates.
    pub(super) fn is_atomic_flag_record(&self, ty: TypeId) -> bool {
        if !self.program.types.qualifiers(ty).is_atomic {
            return false;
        }
        let crate::ir::types::TypeKind::Struct(record) = self.program.types.kind(ty) else {
            return false;
        };
        let record = &self.program.types.records[*record];
        let [field] = record.fields.as_slice() else {
            return false;
        };
        field.name.as_deref() == Some("__val")
            && field.bit_field.is_none()
            && self.program.types.size_of(field.ty) == Some(1)
    }

    pub(super) fn int_ty(&self) -> TypeId {
        self.program.types.int()
    }

    /// The parser represents `_Atomic`, `_Thread_local`, and sometimes
    /// `_Alignas(...)` at the start of a declaration as a macro call followed
    /// by the actual declaration. Fold those markers into the next specifier
    /// sequence.
    pub(super) fn macro_specifier(&mut self, node: &CppSyntaxNode) -> Result<bool, String> {
        if !is_kind(node, K::MacroCall) {
            return Ok(false);
        }
        if let Some(align) = self.parse_alignas_node(node)? {
            if align > 0 {
                self.pending_align = Some(self.pending_align.unwrap_or(0).max(align));
            }
            return Ok(true);
        }
        let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
        if tokens.len() != 1 {
            return Ok(false);
        }
        match tokens[0].text() {
            "_Atomic" => self.pending_atomic = true,
            "_Thread_local" => self.pending_thread_local = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn pending_specifier_error(&self, node: &CppSyntaxNode) -> Option<String> {
        if self.pending_atomic {
            Some(self.error(node, "_Atomic is not followed by a declaration"))
        } else if self.pending_thread_local {
            Some(self.error(node, "_Thread_local is not followed by a declaration"))
        } else if self.pending_align.is_some() {
            Some(self.error(node, "_Alignas is not followed by a declaration"))
        } else {
            None
        }
    }
}

pub(super) fn offset(node: &CppSyntaxNode) -> usize {
    u32::from(node.text_range().start()) as usize
}

pub(super) fn is_kind(node: &CppSyntaxNode, kind: K) -> bool {
    node.kind() == CppKind::Syntax(kind)
}

pub(super) fn child(node: &CppSyntaxNode, kind: K) -> Option<CppSyntaxNode> {
    node.children().find(|child| is_kind(child, kind))
}

pub(super) fn children(node: &CppSyntaxNode, kind: K) -> impl Iterator<Item = CppSyntaxNode> + '_ {
    node.children().filter(move |child| is_kind(child, kind))
}

pub(super) fn single_child(node: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let mut children = node.children();
    let first = children.next()?;
    children.next().is_none().then_some(first)
}

pub(super) fn direct_tokens(
    node: &CppSyntaxNode,
) -> impl Iterator<Item = cpp_parser::CppSyntaxToken> + '_ {
    node.children_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| {
            !(token.kind() == CppKind::Token(Tok::Identifier) && token.text() == "__extension__")
        })
}

pub(super) fn all_tokens(
    node: &CppSyntaxNode,
) -> impl Iterator<Item = cpp_parser::CppSyntaxToken> + '_ {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
}

pub(super) fn is_trivia(token: &cpp_parser::CppSyntaxToken) -> bool {
    use cpp_parser::CppTokenKind as T;
    matches!(
        token.kind(),
        CppKind::Token(
            T::Whitespace | T::Newline | T::LineComment | T::BlockComment | T::LineContinuation
        )
    )
}

pub(super) use cpp_parser::CppTokenKind as Tok;
pub(super) fn identifier(node: &CppSyntaxNode) -> Option<String> {
    let mut tokens = all_tokens(node).filter(|token| !is_trivia(token));
    let first = tokens.next()?;
    if first.kind() != CppKind::Token(Tok::Identifier) || tokens.next().is_some() {
        return None;
    }
    Some(first.text().to_string())
}

pub(super) fn is_calling_convention(name: &str) -> bool {
    matches!(
        name,
        "__cdecl" | "__stdcall" | "__fastcall" | "__thiscall" | "__vectorcall" | "__clrcall"
    )
}
