//! Flatten the lowerer's temporary tree into the persistent arena HIR.

use crate::lower::builder;
use crate::ir::{self as hir, ExprId, StmtId};
use crate::ir::types::{FunctionType, Record, TypeId, TypeKind, TypeTable};

pub fn flatten(program: builder::Program) -> Result<hir::Program, String> {
    let builder::Program {
        types: builder_types,
        globals,
        functions,
        locals,
    } = program;

    let mut types = TypeTable::new();
    for record in &builder_types.records {
        types.records.push(Record {
            name: record.name.clone(),
            fields: Vec::new(),
            size: record.size,
            align: record.align,
            is_union: record.is_union,
            complete: record.complete,
        });
    }
    for (index, record) in builder_types.records.iter().enumerate() {
        let mut fields = Vec::with_capacity(record.fields.len());
        for field in &record.fields {
            fields.push(crate::ir::types::Field {
                name: field.name.clone(),
                ty: intern_type(&mut types, &field.ty)?,
                offset: field.offset,
                bit_width: field.bit_width,
            });
        }
        types.records[index].fields = fields;
    }

    let mut locals_out = Vec::with_capacity(locals.len());
    for local in locals {
        locals_out.push(hir::Local {
            name: local.name,
            ty: intern_type(&mut types, &local.ty)?,
            storage: match local.storage {
                builder::LocalStorage::Stack => hir::LocalStorage::Stack,
                builder::LocalStorage::Global(global) => hir::LocalStorage::Global(global),
            },
            offset: local.offset,
        });
    }

    let mut globals_out = Vec::with_capacity(globals.len());
    for global in globals {
        globals_out.push(hir::Global {
            name: global.name,
            ty: intern_type(&mut types, &global.ty)?,
            is_static: global.is_static,
            defined: global.defined,
            init: global.init.map(|init| hir::GlobalInit {
                bytes: init.bytes,
                relocations: init
                    .relocations
                    .into_iter()
                    .map(|relocation| hir::GlobalReloc {
                        offset: relocation.offset,
                        target: match relocation.target {
                            builder::RelocTarget::Global(id) => hir::RelocTarget::Global(id),
                            builder::RelocTarget::Function(id) => {
                                hir::RelocTarget::Function(id)
                            }
                            builder::RelocTarget::String(bytes) => {
                                hir::RelocTarget::String(bytes)
                            }
                        },
                        addend: relocation.addend,
                    })
                    .collect(),
            }),
            offset: global.offset,
        });
    }

    let mut exprs = Vec::new();
    let mut stmts = Vec::new();
    let mut functions_out = Vec::with_capacity(functions.len());
    for function in functions {
        let ty = intern_type(&mut types, &function.ty)?;
        let body = function
            .body
            .map(|body| flatten_stmt(&mut types, &mut exprs, &mut stmts, body))
            .transpose()?;
        functions_out.push(hir::Function {
            name: function.name,
            ty,
            parameters: function.parameters,
            body,
            is_static: function.is_static,
            offset: function.offset,
        });
    }

    Ok(hir::Program {
        types,
        globals: globals_out,
        functions: functions_out,
        locals: locals_out,
        exprs,
        stmts,
    })
}

fn intern_type(types: &mut TypeTable, ty: &builder::Type) -> Result<TypeId, String> {
    Ok(match ty {
        builder::Type::Void => types.void(),
        builder::Type::Bool => types.primitive(TypeKind::Bool),
        builder::Type::Char => types.primitive(TypeKind::Char),
        builder::Type::SChar => types.primitive(TypeKind::SChar),
        builder::Type::UChar => types.primitive(TypeKind::UChar),
        builder::Type::Short => types.primitive(TypeKind::Short),
        builder::Type::UShort => types.primitive(TypeKind::UShort),
        builder::Type::Int => types.int(),
        builder::Type::UInt => types.primitive(TypeKind::UInt),
        builder::Type::Long => types.primitive(TypeKind::Long),
        builder::Type::ULong => types.primitive(TypeKind::ULong),
        builder::Type::LongLong => types.long_long(),
        builder::Type::ULongLong => types.ulong_long(),
        builder::Type::Float => types.primitive(TypeKind::Float),
        builder::Type::Double => types.double(),
        builder::Type::Pointer(inner) => {
            let inner = intern_type(types, inner)?;
            types.pointer_to(inner)
        }
        builder::Type::Array(element, length) => {
            let element = intern_type(types, element)?;
            types.array_of(element, *length)
        }
        builder::Type::Function(function) => {
            let result = intern_type(types, &function.result)?;
            let mut parameters = Vec::with_capacity(function.parameters.len());
            for parameter in &function.parameters {
                parameters.push(intern_type(types, parameter)?);
            }
            types.function_type(FunctionType {
                result,
                parameters,
                variadic: function.variadic,
            })
        }
        builder::Type::Struct(id) => types.record_type(*id, false),
        builder::Type::Union(id) => types.record_type(*id, true),
    })
}

fn flatten_expr(
    types: &mut TypeTable,
    exprs: &mut Vec<hir::Expr>,
    expr: builder::Expr,
) -> Result<ExprId, String> {
    let builder::Expr { kind, ty, offset } = expr;
    let ty = intern_type(types, &ty)?;
    let kind = match kind {
        builder::ExprKind::Int(value) => hir::ExprKind::Int(value),
        builder::ExprKind::Float(value) => hir::ExprKind::Float(value),
        builder::ExprKind::Local(local) => hir::ExprKind::Local(local),
        builder::ExprKind::Global(global) => hir::ExprKind::Global(global),
        builder::ExprKind::Function(function) => hir::ExprKind::Function(function),
        builder::ExprKind::String(bytes) => hir::ExprKind::String(bytes),
        builder::ExprKind::Decay(inner) => {
            hir::ExprKind::Decay(flatten_expr(types, exprs, *inner)?)
        }
        builder::ExprKind::Deref(inner) => {
            hir::ExprKind::Deref(flatten_expr(types, exprs, *inner)?)
        }
        builder::ExprKind::Member { base, offset } => hir::ExprKind::Member {
            base: flatten_expr(types, exprs, *base)?,
            offset,
        },
        builder::ExprKind::AddressOf(inner) => {
            hir::ExprKind::AddressOf(flatten_expr(types, exprs, *inner)?)
        }
        builder::ExprKind::Index { base, index } => hir::ExprKind::Index {
            base: flatten_expr(types, exprs, *base)?,
            index: flatten_expr(types, exprs, *index)?,
        },
        builder::ExprKind::Call { callee, arguments } => {
            let callee = flatten_expr(types, exprs, *callee)?;
            let mut lowered = Vec::with_capacity(arguments.len());
            for argument in arguments {
                lowered.push(flatten_expr(types, exprs, argument)?);
            }
            hir::ExprKind::Call {
                callee,
                arguments: lowered,
            }
        }
        builder::ExprKind::Cast(inner) => {
            hir::ExprKind::Cast(flatten_expr(types, exprs, *inner)?)
        }
        builder::ExprKind::Unary { op, operand } => hir::ExprKind::Unary {
            op: match op {
                builder::UnaryOp::Plus => hir::UnaryOp::Plus,
                builder::UnaryOp::Negate => hir::UnaryOp::Negate,
                builder::UnaryOp::LogicalNot => hir::UnaryOp::LogicalNot,
                builder::UnaryOp::BitNot => hir::UnaryOp::BitNot,
            },
            operand: flatten_expr(types, exprs, *operand)?,
        },
        builder::ExprKind::Binary { op, left, right } => hir::ExprKind::Binary {
            op: map_binary(op),
            left: flatten_expr(types, exprs, *left)?,
            right: flatten_expr(types, exprs, *right)?,
        },
        builder::ExprKind::Assign {
            op,
            op_ty,
            target,
            value,
        } => hir::ExprKind::Assign {
            op: op.map(map_binary),
            op_ty: intern_type(types, &op_ty)?,
            target: flatten_expr(types, exprs, *target)?,
            value: flatten_expr(types, exprs, *value)?,
        },
        builder::ExprKind::Conditional {
            condition,
            then_expr,
            else_expr,
        } => hir::ExprKind::Conditional {
            condition: flatten_expr(types, exprs, *condition)?,
            then_expr: flatten_expr(types, exprs, *then_expr)?,
            else_expr: flatten_expr(types, exprs, *else_expr)?,
        },
        builder::ExprKind::Comma(expressions) => {
            let mut lowered = Vec::with_capacity(expressions.len());
            for expression in expressions {
                lowered.push(flatten_expr(types, exprs, expression)?);
            }
            hir::ExprKind::Comma(lowered)
        }
        builder::ExprKind::IncDec {
            target,
            delta,
            prefix,
        } => hir::ExprKind::IncDec {
            target: flatten_expr(types, exprs, *target)?,
            delta,
            prefix,
        },
    };
    let id = exprs.len() as ExprId;
    exprs.push(hir::Expr { kind, ty, offset });
    Ok(id)
}

fn map_binary(op: builder::BinaryOp) -> hir::BinaryOp {
    match op {
        builder::BinaryOp::Add => hir::BinaryOp::Add,
        builder::BinaryOp::Subtract => hir::BinaryOp::Subtract,
        builder::BinaryOp::Multiply => hir::BinaryOp::Multiply,
        builder::BinaryOp::Divide => hir::BinaryOp::Divide,
        builder::BinaryOp::Remainder => hir::BinaryOp::Remainder,
        builder::BinaryOp::ShiftLeft => hir::BinaryOp::ShiftLeft,
        builder::BinaryOp::ShiftRight => hir::BinaryOp::ShiftRight,
        builder::BinaryOp::Less => hir::BinaryOp::Less,
        builder::BinaryOp::LessEqual => hir::BinaryOp::LessEqual,
        builder::BinaryOp::Greater => hir::BinaryOp::Greater,
        builder::BinaryOp::GreaterEqual => hir::BinaryOp::GreaterEqual,
        builder::BinaryOp::Equal => hir::BinaryOp::Equal,
        builder::BinaryOp::NotEqual => hir::BinaryOp::NotEqual,
        builder::BinaryOp::BitAnd => hir::BinaryOp::BitAnd,
        builder::BinaryOp::BitOr => hir::BinaryOp::BitOr,
        builder::BinaryOp::BitXor => hir::BinaryOp::BitXor,
        builder::BinaryOp::LogicalAnd => hir::BinaryOp::LogicalAnd,
        builder::BinaryOp::LogicalOr => hir::BinaryOp::LogicalOr,
    }
}

fn flatten_initializer(
    types: &mut TypeTable,
    exprs: &mut Vec<hir::Expr>,
    initializer: builder::Initializer,
) -> Result<hir::Initializer, String> {
    let mut ops = Vec::with_capacity(initializer.ops.len());
    for op in initializer.ops {
        ops.push(match op {
            builder::InitOp::Store { offset, ty, value } => hir::InitOp::Store {
                offset,
                ty: intern_type(types, &ty)?,
                value: flatten_expr(types, exprs, value)?,
            },
            builder::InitOp::Copy { offset, ty, value } => hir::InitOp::Copy {
                offset,
                ty: intern_type(types, &ty)?,
                value: flatten_expr(types, exprs, value)?,
            },
            builder::InitOp::Bytes { offset, bytes } => hir::InitOp::Bytes { offset, bytes },
        });
    }
    Ok(hir::Initializer {
        size: initializer.size,
        ops,
    })
}

fn flatten_stmt(
    types: &mut TypeTable,
    exprs: &mut Vec<hir::Expr>,
    stmts: &mut Vec<hir::Stmt>,
    stmt: builder::Stmt,
) -> Result<StmtId, String> {
    let offset = statement_offset(&stmt);
    let kind = match stmt {
        builder::Stmt::Block(statements) => {
            let mut lowered = Vec::with_capacity(statements.len());
            for statement in statements {
                lowered.push(flatten_stmt(types, exprs, stmts, statement)?);
            }
            hir::StmtKind::Block(lowered)
        }
        builder::Stmt::Decl(declarations) => {
            let mut lowered = Vec::with_capacity(declarations.len());
            for (local, initializer) in declarations {
                let initializer = initializer
                    .map(|initializer| flatten_initializer(types, exprs, initializer))
                    .transpose()?;
                lowered.push((local, initializer));
            }
            hir::StmtKind::Decl(lowered)
        }
        builder::Stmt::Expr(expression) => {
            hir::StmtKind::Expr(flatten_expr(types, exprs, expression)?)
        }
        builder::Stmt::If {
            condition,
            then_branch,
            else_branch,
        } => hir::StmtKind::If {
            condition: flatten_expr(types, exprs, condition)?,
            then_branch: flatten_stmt(types, exprs, stmts, *then_branch)?,
            else_branch: else_branch
                .map(|branch| flatten_stmt(types, exprs, stmts, *branch))
                .transpose()?,
        },
        builder::Stmt::While { condition, body } => hir::StmtKind::While {
            condition: flatten_expr(types, exprs, condition)?,
            body: flatten_stmt(types, exprs, stmts, *body)?,
        },
        builder::Stmt::DoWhile { body, condition } => hir::StmtKind::DoWhile {
            body: flatten_stmt(types, exprs, stmts, *body)?,
            condition: flatten_expr(types, exprs, condition)?,
        },
        builder::Stmt::For {
            init,
            condition,
            step,
            body,
        } => hir::StmtKind::For {
            init: init
                .map(|init| flatten_stmt(types, exprs, stmts, *init))
                .transpose()?,
            condition: condition
                .map(|condition| flatten_expr(types, exprs, condition))
                .transpose()?,
            step: step
                .map(|step| flatten_expr(types, exprs, step))
                .transpose()?,
            body: flatten_stmt(types, exprs, stmts, *body)?,
        },
        builder::Stmt::Switch {
            value,
            cases,
            default,
            body,
        } => hir::StmtKind::Switch {
            value: flatten_expr(types, exprs, value)?,
            cases,
            default,
            body: flatten_stmt(types, exprs, stmts, *body)?,
        },
        builder::Stmt::Label(name) => hir::StmtKind::Label(name),
        builder::Stmt::Goto(name) => hir::StmtKind::Goto(name),
        builder::Stmt::Break => hir::StmtKind::Break,
        builder::Stmt::Continue => hir::StmtKind::Continue,
        builder::Stmt::Return(value) => hir::StmtKind::Return(
            value
                .map(|value| flatten_expr(types, exprs, value))
                .transpose()?,
        ),
        builder::Stmt::Empty => hir::StmtKind::Empty,
    };
    let id = stmts.len() as StmtId;
    stmts.push(hir::Stmt { kind, offset });
    Ok(id)
}

fn statement_offset(statement: &builder::Stmt) -> usize {
    match statement {
        builder::Stmt::Expr(expression) => expression.offset,
        builder::Stmt::Return(Some(expression)) => expression.offset,
        _ => 0,
    }
}
