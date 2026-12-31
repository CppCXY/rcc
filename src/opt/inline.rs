use std::collections::{HashMap, HashSet};

use crate::ir::types::{TypeId, TypeKind};
use crate::ir::{
    BinaryOp, ExprId, ExprKind, FunctionId, InitOp, Initializer, Local, LocalId, LocalStorage,
    Program, StmtId, StmtKind,
};
use crate::opt::INLINE_END_LABEL_PREFIX;

/// Maximum number of HIR nodes in a function eligible for inlining.
const MAX_CALLEE_NODES: usize = 128;
/// Maximum number of cloned HIR nodes added to one caller.
const MAX_CALLER_GROWTH: usize = 2048;
/// Limits on automatic storage in an inlined function.
const MAX_LOCAL_BYTES: usize = 512;
const MAX_TOTAL_LOCAL_BYTES: usize = 2048;

#[derive(Clone)]
struct Candidate {
    parameters: Vec<LocalId>,
    result: TypeId,
    body: StmtId,
    nodes: usize,
}

/// Inline small direct calls inside a translation unit.
///
/// Inlining works on a single HIR `Program`, so it only considers functions
/// defined in the same translation unit. Variadic, aggregate-typed,
/// label-based, or otherwise expensive functions are left untouched. The
/// candidate's own body is not rewritten, so inlining is one level deep and
/// recursive calls in a cloned body stay out-of-line. Small helpers are the
/// common case in C code and avoid the per-call prologue and register-save
/// overhead of the target ABI.
pub(super) fn inline_functions(program: &mut Program) -> Result<usize, String> {
    let candidates = find_candidates(program);
    if candidates.is_empty() {
        return Ok(0);
    }

    let callers: Vec<FunctionId> = program
        .functions
        .iter()
        .enumerate()
        .filter(|(id, function)| function.body.is_some() && !candidates.contains_key(id))
        .map(|(id, _)| id)
        .collect();
    let mut inlined = 0;
    for caller in callers {
        let body = program.functions[caller]
            .body
            .ok_or_else(|| "inliner selected a function without a body".to_string())?;
        let mut inliner = Inliner {
            program,
            candidates: &candidates,
            caller,
            next_site: 0,
            remaining_growth: MAX_CALLER_GROWTH,
            inlined: 0,
        };
        let new_body = inliner.rewrite_statement(body)?;
        inliner.program.functions[caller].body = Some(new_body);
        inlined += inliner.inlined;
    }
    Ok(inlined)
}

fn is_scalar(program: &Program, ty: TypeId) -> bool {
    let types = &program.types;
    types.is_integer(ty) || types.is_float(ty) || types.is_pointer(ty)
}

fn is_setjmp_name(name: &str) -> bool {
    matches!(
        name,
        "setjmp"
            | "setjmpex"
            | "_setjmp"
            | "_setjmpex"
            | "__intrinsic_setjmp"
            | "__intrinsic_setjmpex"
    )
}

fn direct_function_id(program: &Program, expression: ExprId) -> Option<FunctionId> {
    match &program.expr(expression).kind {
        ExprKind::Function(function) => Some(*function),
        ExprKind::Decay(inner) | ExprKind::Cast(inner) => direct_function_id(program, *inner),
        _ => None,
    }
}

fn find_candidates(program: &Program) -> HashMap<FunctionId, Candidate> {
    let mut candidates = HashMap::new();
    for (id, function) in program.functions.iter().enumerate() {
        let Some(body) = function.body else {
            continue;
        };
        let TypeKind::Function(function_type) = program.types.kind(function.ty) else {
            continue;
        };
        if function_type.variadic
            || function.parameters.len() != function_type.parameters.len()
            || is_setjmp_name(&function.name)
            || !is_scalar(program, function_type.result)
            || !function_type
                .parameters
                .iter()
                .all(|ty| is_scalar(program, *ty))
        {
            continue;
        }
        let mut parameter_types_match = true;
        for (index, local) in function.parameters.iter().enumerate() {
            let data = &program.locals[*local];
            if data.storage != LocalStorage::Stack
                || data.ty != function_type.parameters[index]
                || !is_scalar(program, data.ty)
            {
                parameter_types_match = false;
                break;
            }
        }
        if !parameter_types_match {
            continue;
        }
        let mut scan = Scan::new(program);
        for &parameter in &function.parameters {
            scan.add_local(parameter);
        }
        scan.statement(body);
        if !scan.valid || !scan.has_return {
            continue;
        }
        candidates.insert(
            id,
            Candidate {
                parameters: function.parameters.clone(),
                result: function_type.result,
                body,
                nodes: scan.nodes,
            },
        );
    }
    candidates
}

struct Scan<'a> {
    program: &'a Program,
    statements: HashSet<StmtId>,
    expressions: HashSet<ExprId>,
    nodes: usize,
    local_bytes: usize,
    valid: bool,
    has_return: bool,
}

impl<'a> Scan<'a> {
    fn new(program: &'a Program) -> Self {
        Self {
            program,
            statements: HashSet::new(),
            expressions: HashSet::new(),
            nodes: 0,
            local_bytes: 0,
            valid: true,
            has_return: false,
        }
    }

    fn count(&mut self) {
        self.nodes += 1;
        if self.nodes > MAX_CALLEE_NODES {
            self.valid = false;
        }
    }

    fn add_local(&mut self, local: LocalId) {
        let ty = self.program.locals[local].ty;
        let Some(size) = self.program.types.size_of(ty) else {
            self.valid = false;
            return;
        };
        if size > MAX_LOCAL_BYTES {
            self.valid = false;
            return;
        }
        self.local_bytes = self.local_bytes.saturating_add(size);
        if self.local_bytes > MAX_TOTAL_LOCAL_BYTES {
            self.valid = false;
        }
    }

    fn initializer(&mut self, initializer: &Initializer) {
        for op in &initializer.ops {
            if let InitOp::Store { value, .. }
            | InitOp::Copy { value, .. }
            | InitOp::BitField { value, .. } = op
            {
                self.expression(*value);
            }
        }
    }

    fn statement(&mut self, id: StmtId) {
        if !self.valid || !self.statements.insert(id) {
            return;
        }
        self.count();
        let kind = self.program.stmt(id).kind.clone();
        match kind {
            StmtKind::Block(statements) => {
                for statement in statements {
                    self.statement(statement);
                }
            }
            StmtKind::Decl(declarations) => {
                for (local, initializer) in declarations {
                    self.add_local(local);
                    if let Some(initializer) = initializer {
                        self.initializer(&initializer);
                    }
                }
            }
            StmtKind::Expr(expression) => self.expression(expression),
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expression(condition);
                self.statement(then_branch);
                if let Some(else_branch) = else_branch {
                    self.statement(else_branch);
                }
            }
            StmtKind::While { condition, body } => {
                self.expression(condition);
                self.statement(body);
            }
            StmtKind::DoWhile { body, condition } => {
                self.statement(body);
                self.expression(condition);
            }
            StmtKind::For {
                init,
                condition,
                step,
                body,
            } => {
                if let Some(init) = init {
                    self.statement(init);
                }
                if let Some(condition) = condition {
                    self.expression(condition);
                }
                if let Some(step) = step {
                    self.expression(step);
                }
                self.statement(body);
            }
            StmtKind::Return(value) => {
                self.has_return = true;
                if let Some(value) = value {
                    self.expression(value);
                } else {
                    self.valid = false;
                }
            }
            StmtKind::Switch { .. }
            | StmtKind::Label(_)
            | StmtKind::Goto(_)
            | StmtKind::ComputedGoto(_) => self.valid = false,
            StmtKind::Break | StmtKind::Continue | StmtKind::Empty => {}
        }
    }

    fn expression(&mut self, id: ExprId) {
        if !self.valid || !self.expressions.insert(id) {
            return;
        }
        self.count();
        let kind = self.program.expr(id).kind.clone();
        match kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Local(_)
            | ExprKind::Global(_)
            | ExprKind::Function(_)
            | ExprKind::String(_) => {}
            ExprKind::LabelAddress(_) => self.valid = false,
            ExprKind::Decay(value)
            | ExprKind::Deref(value)
            | ExprKind::Rvalue(value)
            | ExprKind::AddressOf(value)
            | ExprKind::Cast(value)
            | ExprKind::Unary { operand: value, .. }
            | ExprKind::Member { base: value, .. }
            | ExprKind::IncDec { target: value, .. } => self.expression(value),
            ExprKind::Index { base, index } => {
                self.expression(base);
                self.expression(index);
            }
            ExprKind::Call { callee, arguments } => {
                if direct_function_id(self.program, callee)
                    .is_some_and(|function| is_setjmp_name(&self.program.functions[function].name))
                {
                    self.valid = false;
                    return;
                }
                self.expression(callee);
                for argument in arguments {
                    self.expression(argument);
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.expression(left);
                self.expression(right);
            }
            ExprKind::Assign { target, value, .. } => {
                self.expression(target);
                self.expression(value);
            }
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                self.expression(condition);
                self.expression(then_expr);
                self.expression(else_expr);
            }
            ExprKind::Comma(expressions) => {
                for expression in expressions {
                    self.expression(expression);
                }
            }
            ExprKind::Atomic {
                pointer,
                value,
                expected,
                ..
            } => {
                self.expression(pointer);
                if let Some(value) = value {
                    self.expression(value);
                }
                if let Some(expected) = expected {
                    self.expression(expected);
                }
            }
            ExprKind::AtomicFence { .. } => {}
            ExprKind::AtomicLockFree { size, pointer } => {
                self.expression(size);
                self.expression(pointer);
            }
            ExprKind::StmtExpr { .. } => self.valid = false,
            ExprKind::VaStart { .. }
            | ExprKind::VaArg { .. }
            | ExprKind::VaEnd { .. }
            | ExprKind::VaCopy { .. } => self.valid = false,
        }
    }
}

struct CloneContext {
    locals: HashMap<LocalId, LocalId>,
    expressions: HashMap<ExprId, ExprId>,
    statements: HashMap<StmtId, StmtId>,
    result_expression: ExprId,
    result_ty: TypeId,
    end_label: String,
}

struct Inliner<'a> {
    program: &'a mut Program,
    candidates: &'a HashMap<FunctionId, Candidate>,
    caller: FunctionId,
    next_site: usize,
    remaining_growth: usize,
    inlined: usize,
}

impl Inliner<'_> {
    fn push_expr(&mut self, kind: ExprKind, ty: TypeId, offset: usize) -> Result<ExprId, String> {
        let id = ExprId::try_from(self.program.exprs.len())
            .map_err(|_| "too many expressions after inlining".to_string())?;
        self.program
            .exprs
            .push(crate::ir::Expr { kind, ty, offset });
        Ok(id)
    }

    fn push_stmt(&mut self, kind: StmtKind, offset: usize) -> Result<StmtId, String> {
        let id = StmtId::try_from(self.program.stmts.len())
            .map_err(|_| "too many statements after inlining".to_string())?;
        self.program.stmts.push(crate::ir::Stmt { kind, offset });
        Ok(id)
    }

    fn new_local(
        &mut self,
        name: String,
        ty: TypeId,
        storage: LocalStorage,
        offset: usize,
        align: Option<usize>,
    ) -> LocalId {
        let id = self.program.locals.len();
        self.program.locals.push(Local {
            name,
            ty,
            storage,
            offset,
            align,
            vla: None,
        });
        id
    }

    fn map_local(&mut self, context: &mut CloneContext, old: LocalId) -> LocalId {
        if let Some(&new) = context.locals.get(&old) {
            return new;
        }
        let data = self.program.locals[old].clone();
        let new = self.new_local(data.name, data.ty, data.storage, data.offset, data.align);
        context.locals.insert(old, new);
        new
    }

    fn wrap(&mut self, mut prefix: Vec<StmtId>, statement: StmtId) -> Result<StmtId, String> {
        if prefix.is_empty() {
            return Ok(statement);
        }
        let offset = self.program.stmt(statement).offset;
        prefix.push(statement);
        self.push_stmt(StmtKind::Block(prefix), offset)
    }

    fn rewrite_statement(&mut self, id: StmtId) -> Result<StmtId, String> {
        let offset = self.program.stmt(id).offset;
        let kind = self.program.stmt(id).kind.clone();
        match kind {
            StmtKind::Block(statements) => {
                let mut rewritten = Vec::with_capacity(statements.len());
                for statement in statements {
                    rewritten.push(self.rewrite_statement(statement)?);
                }
                self.program.stmts[id as usize].kind = StmtKind::Block(rewritten);
                Ok(id)
            }
            StmtKind::Decl(_) => Ok(id),
            StmtKind::Expr(expression) => {
                let mut prefix = Vec::new();
                let expression = self.rewrite_expression(expression, &mut prefix)?;
                if prefix.is_empty() {
                    self.program.stmts[id as usize].kind = StmtKind::Expr(expression);
                    Ok(id)
                } else {
                    let statement = self.push_stmt(StmtKind::Expr(expression), offset)?;
                    self.wrap(prefix, statement)
                }
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let mut prefix = Vec::new();
                let condition = self.rewrite_expression(condition, &mut prefix)?;
                let then_branch = self.rewrite_statement(then_branch)?;
                let else_branch = match else_branch {
                    Some(branch) => Some(self.rewrite_statement(branch)?),
                    None => None,
                };
                self.program.stmts[id as usize].kind = StmtKind::If {
                    condition,
                    then_branch,
                    else_branch,
                };
                self.wrap(prefix, id)
            }
            StmtKind::While { condition, body } => {
                let body = self.rewrite_statement(body)?;
                self.program.stmts[id as usize].kind = StmtKind::While { condition, body };
                Ok(id)
            }
            StmtKind::DoWhile { body, condition } => {
                let body = self.rewrite_statement(body)?;
                self.program.stmts[id as usize].kind = StmtKind::DoWhile { body, condition };
                Ok(id)
            }
            StmtKind::For {
                init,
                condition,
                step,
                body,
            } => {
                let init = match init {
                    Some(init) => Some(self.rewrite_statement(init)?),
                    None => None,
                };
                let body = self.rewrite_statement(body)?;
                self.program.stmts[id as usize].kind = StmtKind::For {
                    init,
                    condition,
                    step,
                    body,
                };
                Ok(id)
            }
            StmtKind::Switch {
                value,
                cases,
                default,
                body,
            } => {
                let mut prefix = Vec::new();
                let value = self.rewrite_expression(value, &mut prefix)?;
                let body = self.rewrite_statement(body)?;
                self.program.stmts[id as usize].kind = StmtKind::Switch {
                    value,
                    cases,
                    default,
                    body,
                };
                self.wrap(prefix, id)
            }
            StmtKind::Return(value) => {
                let Some(value) = value else {
                    return Ok(id);
                };
                let mut prefix = Vec::new();
                let value = self.rewrite_expression(value, &mut prefix)?;
                self.program.stmts[id as usize].kind = StmtKind::Return(Some(value));
                self.wrap(prefix, id)
            }
            StmtKind::Label(_)
            | StmtKind::Goto(_)
            | StmtKind::ComputedGoto(_)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Empty => Ok(id),
        }
    }

    fn rewrite_expression(
        &mut self,
        id: ExprId,
        prefix: &mut Vec<StmtId>,
    ) -> Result<ExprId, String> {
        let node = self.program.expr(id).clone();
        let offset = node.offset;
        let ty = node.ty;
        match node.kind {
            ExprKind::Call { callee, arguments } => {
                if let Some(function) = direct_function_id(self.program, callee)
                    && let Some(candidate) = self.candidates.get(&function).cloned()
                    && candidate.parameters.len() == arguments.len()
                    && candidate.result == ty
                    && candidate.nodes <= self.remaining_growth
                    && arguments
                        .iter()
                        .zip(&candidate.parameters)
                        .all(|(argument, parameter)| {
                            self.program.expr(*argument).ty == self.program.locals[*parameter].ty
                        })
                {
                    let mut new_arguments = Vec::with_capacity(arguments.len());
                    for argument in arguments {
                        new_arguments.push(self.rewrite_expression(argument, prefix)?);
                    }
                    return self.inline_call(&candidate, new_arguments, ty, offset, prefix);
                }
                let new_callee = self.rewrite_expression(callee, prefix)?;
                let mut new_arguments = Vec::with_capacity(arguments.len());
                let mut changed = new_callee != callee;
                for argument in arguments {
                    let new_argument = self.rewrite_expression(argument, prefix)?;
                    changed |= new_argument != argument;
                    new_arguments.push(new_argument);
                }
                if changed {
                    self.push_expr(
                        ExprKind::Call {
                            callee: new_callee,
                            arguments: new_arguments,
                        },
                        ty,
                        offset,
                    )
                } else {
                    Ok(id)
                }
            }
            ExprKind::Binary {
                op: op @ (BinaryOp::LogicalAnd | BinaryOp::LogicalOr),
                left,
                right,
            } => {
                let new_left = self.rewrite_expression(left, prefix)?;
                if new_left == left {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Binary {
                            op,
                            left: new_left,
                            right,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let new_condition = self.rewrite_expression(condition, prefix)?;
                if new_condition == condition {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Conditional {
                            condition: new_condition,
                            then_expr,
                            else_expr,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Comma(mut expressions) => {
                let Some(&first) = expressions.first() else {
                    return Ok(id);
                };
                let new_first = self.rewrite_expression(first, prefix)?;
                if new_first == first {
                    Ok(id)
                } else {
                    expressions[0] = new_first;
                    self.push_expr(ExprKind::Comma(expressions), ty, offset)
                }
            }
            ExprKind::Decay(inner) => {
                let new_inner = self.rewrite_expression(inner, prefix)?;
                if new_inner == inner {
                    Ok(id)
                } else {
                    self.push_expr(ExprKind::Decay(new_inner), ty, offset)
                }
            }
            ExprKind::Rvalue(inner) => {
                let new_inner = self.rewrite_expression(inner, prefix)?;
                if new_inner == inner {
                    Ok(id)
                } else {
                    self.push_expr(ExprKind::Rvalue(new_inner), ty, offset)
                }
            }
            ExprKind::Deref(inner) => {
                let new_inner = self.rewrite_expression(inner, prefix)?;
                if new_inner == inner {
                    Ok(id)
                } else {
                    self.push_expr(ExprKind::Deref(new_inner), ty, offset)
                }
            }
            ExprKind::AddressOf(inner) => {
                let new_inner = self.rewrite_expression(inner, prefix)?;
                if new_inner == inner {
                    Ok(id)
                } else {
                    self.push_expr(ExprKind::AddressOf(new_inner), ty, offset)
                }
            }
            ExprKind::Cast(inner) => {
                let new_inner = self.rewrite_expression(inner, prefix)?;
                if new_inner == inner {
                    Ok(id)
                } else {
                    self.push_expr(ExprKind::Cast(new_inner), ty, offset)
                }
            }
            ExprKind::Member {
                base,
                offset: member_offset,
                bit_field,
            } => {
                let new_base = self.rewrite_expression(base, prefix)?;
                if new_base == base {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Member {
                            base: new_base,
                            offset: member_offset,
                            bit_field,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Index { base, index } => {
                let new_base = self.rewrite_expression(base, prefix)?;
                let new_index = self.rewrite_expression(index, prefix)?;
                if new_base == base && new_index == index {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Index {
                            base: new_base,
                            index: new_index,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Unary { op, operand } => {
                let new_operand = self.rewrite_expression(operand, prefix)?;
                if new_operand == operand {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Unary {
                            op,
                            operand: new_operand,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Binary { op, left, right } => {
                let new_left = self.rewrite_expression(left, prefix)?;
                let new_right = self.rewrite_expression(right, prefix)?;
                if new_left == left && new_right == right {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Binary {
                            op,
                            left: new_left,
                            right: new_right,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Assign {
                op,
                op_ty,
                target,
                value,
            } => {
                let new_target = self.rewrite_expression(target, prefix)?;
                let new_value = self.rewrite_expression(value, prefix)?;
                if new_target == target && new_value == value {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Assign {
                            op,
                            op_ty,
                            target: new_target,
                            value: new_value,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::IncDec {
                target,
                delta,
                prefix: is_prefix,
            } => {
                let new_target = self.rewrite_expression(target, prefix)?;
                if new_target == target {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::IncDec {
                            target: new_target,
                            delta,
                            prefix: is_prefix,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Atomic {
                op,
                value_ty,
                pointer,
                value,
                expected,
            } => {
                let new_pointer = self.rewrite_expression(pointer, prefix)?;
                let new_value = match value {
                    Some(value) => Some(self.rewrite_expression(value, prefix)?),
                    None => None,
                };
                let new_expected = match expected {
                    Some(expected) => Some(self.rewrite_expression(expected, prefix)?),
                    None => None,
                };
                if new_pointer == pointer && new_value == value && new_expected == expected {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::Atomic {
                            op,
                            value_ty,
                            pointer: new_pointer,
                            value: new_value,
                            expected: new_expected,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::AtomicFence { .. } | ExprKind::StmtExpr { .. } => Ok(id),
            ExprKind::AtomicLockFree { size, pointer } => {
                let new_size = self.rewrite_expression(size, prefix)?;
                let new_pointer = self.rewrite_expression(pointer, prefix)?;
                if new_size == size && new_pointer == pointer {
                    Ok(id)
                } else {
                    self.push_expr(
                        ExprKind::AtomicLockFree {
                            size: new_size,
                            pointer: new_pointer,
                        },
                        ty,
                        offset,
                    )
                }
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Local(_)
            | ExprKind::Global(_)
            | ExprKind::Function(_)
            | ExprKind::String(_)
            | ExprKind::LabelAddress(_)
            | ExprKind::VaStart { .. }
            | ExprKind::VaArg { .. }
            | ExprKind::VaEnd { .. }
            | ExprKind::VaCopy { .. } => Ok(id),
        }
    }

    fn inline_call(
        &mut self,
        candidate: &Candidate,
        arguments: Vec<ExprId>,
        result_ty: TypeId,
        offset: usize,
        prefix: &mut Vec<StmtId>,
    ) -> Result<ExprId, String> {
        let site = self.next_site;
        self.next_site += 1;
        self.inlined += 1;
        self.remaining_growth = self.remaining_growth.saturating_sub(candidate.nodes);

        let result_local = self.new_local(
            format!("__rcc_inline_result_{}_{}", self.caller, site),
            result_ty,
            LocalStorage::Stack,
            offset,
            None,
        );
        let result_expression = self.push_expr(ExprKind::Local(result_local), result_ty, offset)?;
        let end_label = format!("{INLINE_END_LABEL_PREFIX}{}_{}", self.caller, site);
        let mut context = CloneContext {
            locals: HashMap::new(),
            expressions: HashMap::new(),
            statements: HashMap::new(),
            result_expression,
            result_ty,
            end_label: end_label.clone(),
        };

        let mut parameter_locals = Vec::with_capacity(candidate.parameters.len());
        for &parameter in &candidate.parameters {
            parameter_locals.push(self.map_local(&mut context, parameter));
        }
        let mut declarations = Vec::with_capacity(parameter_locals.len() + 1);
        for &local in &parameter_locals {
            declarations.push((local, None));
        }
        declarations.push((result_local, None));
        let declaration = self.push_stmt(StmtKind::Decl(declarations), offset)?;
        prefix.push(declaration);

        for (local, argument) in parameter_locals.iter().copied().zip(arguments) {
            let ty = self.program.locals[local].ty;
            let target = self.push_expr(ExprKind::Local(local), ty, offset)?;
            let assignment = self.push_expr(
                ExprKind::Assign {
                    op: None,
                    op_ty: ty,
                    target,
                    value: argument,
                },
                ty,
                offset,
            )?;
            prefix.push(self.push_stmt(StmtKind::Expr(assignment), offset)?);
        }

        let body = candidate.body;
        let cloned_body = self.clone_statement(&mut context, body)?;
        prefix.push(cloned_body);
        prefix.push(self.push_stmt(StmtKind::Label(end_label), offset)?);
        Ok(result_expression)
    }

    fn clone_initializer(
        &mut self,
        context: &mut CloneContext,
        initializer: &Initializer,
    ) -> Result<Initializer, String> {
        let mut cloned = initializer.clone();
        for op in &mut cloned.ops {
            if let InitOp::Store { value, .. }
            | InitOp::Copy { value, .. }
            | InitOp::BitField { value, .. } = op
            {
                *value = self.clone_expression(context, *value)?;
            }
        }
        Ok(cloned)
    }

    fn clone_statement(
        &mut self,
        context: &mut CloneContext,
        old: StmtId,
    ) -> Result<StmtId, String> {
        if let Some(&new) = context.statements.get(&old) {
            return Ok(new);
        }
        let statement = self.program.stmt(old).clone();
        let offset = statement.offset;
        let kind = match statement.kind {
            StmtKind::Block(statements) => {
                let mut cloned = Vec::with_capacity(statements.len());
                for statement in statements {
                    cloned.push(self.clone_statement(context, statement)?);
                }
                StmtKind::Block(cloned)
            }
            StmtKind::Decl(declarations) => {
                let mut cloned = Vec::with_capacity(declarations.len());
                for (local, initializer) in declarations {
                    let local = self.map_local(context, local);
                    let initializer = match initializer {
                        Some(initializer) => Some(self.clone_initializer(context, &initializer)?),
                        None => None,
                    };
                    cloned.push((local, initializer));
                }
                StmtKind::Decl(cloned)
            }
            StmtKind::Expr(expression) => {
                StmtKind::Expr(self.clone_expression(context, expression)?)
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => StmtKind::If {
                condition: self.clone_expression(context, condition)?,
                then_branch: self.clone_statement(context, then_branch)?,
                else_branch: match else_branch {
                    Some(branch) => Some(self.clone_statement(context, branch)?),
                    None => None,
                },
            },
            StmtKind::While { condition, body } => StmtKind::While {
                condition: self.clone_expression(context, condition)?,
                body: self.clone_statement(context, body)?,
            },
            StmtKind::DoWhile { body, condition } => StmtKind::DoWhile {
                body: self.clone_statement(context, body)?,
                condition: self.clone_expression(context, condition)?,
            },
            StmtKind::For {
                init,
                condition,
                step,
                body,
            } => StmtKind::For {
                init: match init {
                    Some(init) => Some(self.clone_statement(context, init)?),
                    None => None,
                },
                condition: match condition {
                    Some(condition) => Some(self.clone_expression(context, condition)?),
                    None => None,
                },
                step: match step {
                    Some(step) => Some(self.clone_expression(context, step)?),
                    None => None,
                },
                body: self.clone_statement(context, body)?,
            },
            StmtKind::Switch { .. }
            | StmtKind::Label(_)
            | StmtKind::Goto(_)
            | StmtKind::ComputedGoto(_) => {
                return Err(format!(
                    "cannot inline function containing label-based control flow at offset {offset}"
                ));
            }
            StmtKind::Return(Some(value)) => {
                let value = self.clone_expression(context, value)?;
                let assignment = self.push_expr(
                    ExprKind::Assign {
                        op: None,
                        op_ty: context.result_ty,
                        target: context.result_expression,
                        value,
                    },
                    context.result_ty,
                    offset,
                )?;
                let assignment = self.push_stmt(StmtKind::Expr(assignment), offset)?;
                let end = context.end_label.clone();
                let jump = self.push_stmt(StmtKind::Goto(end), offset)?;
                StmtKind::Block(vec![assignment, jump])
            }
            StmtKind::Return(None) => {
                return Err("cannot inline a non-void function with an empty return".into());
            }
            StmtKind::Break => StmtKind::Break,
            StmtKind::Continue => StmtKind::Continue,
            StmtKind::Empty => StmtKind::Empty,
        };
        let new = self.push_stmt(kind, offset)?;
        context.statements.insert(old, new);
        Ok(new)
    }

    fn clone_expression(
        &mut self,
        context: &mut CloneContext,
        old: ExprId,
    ) -> Result<ExprId, String> {
        if let Some(&new) = context.expressions.get(&old) {
            return Ok(new);
        }
        let expression = self.program.expr(old).clone();
        let ty = expression.ty;
        let offset = expression.offset;
        let kind = match expression.kind {
            ExprKind::Int(value) => ExprKind::Int(value),
            ExprKind::Float(value) => ExprKind::Float(value),
            ExprKind::Local(local) => ExprKind::Local(self.map_local(context, local)),
            ExprKind::Global(global) => ExprKind::Global(global),
            ExprKind::Function(function) => ExprKind::Function(function),
            ExprKind::String(bytes) => ExprKind::String(bytes),
            ExprKind::Rvalue(inner) => ExprKind::Rvalue(self.clone_expression(context, inner)?),
            ExprKind::Decay(inner) => ExprKind::Decay(self.clone_expression(context, inner)?),
            ExprKind::Deref(inner) => ExprKind::Deref(self.clone_expression(context, inner)?),
            ExprKind::Member {
                base,
                offset,
                bit_field,
            } => ExprKind::Member {
                base: self.clone_expression(context, base)?,
                offset,
                bit_field,
            },
            ExprKind::AddressOf(inner) => {
                ExprKind::AddressOf(self.clone_expression(context, inner)?)
            }
            ExprKind::Index { base, index } => ExprKind::Index {
                base: self.clone_expression(context, base)?,
                index: self.clone_expression(context, index)?,
            },
            ExprKind::Call { callee, arguments } => {
                let callee = self.clone_expression(context, callee)?;
                let mut cloned = Vec::with_capacity(arguments.len());
                for argument in arguments {
                    cloned.push(self.clone_expression(context, argument)?);
                }
                ExprKind::Call {
                    callee,
                    arguments: cloned,
                }
            }
            ExprKind::Cast(inner) => ExprKind::Cast(self.clone_expression(context, inner)?),
            ExprKind::Unary { op, operand } => ExprKind::Unary {
                op,
                operand: self.clone_expression(context, operand)?,
            },
            ExprKind::Binary { op, left, right } => ExprKind::Binary {
                op,
                left: self.clone_expression(context, left)?,
                right: self.clone_expression(context, right)?,
            },
            ExprKind::Assign {
                op,
                op_ty,
                target,
                value,
            } => ExprKind::Assign {
                op,
                op_ty,
                target: self.clone_expression(context, target)?,
                value: self.clone_expression(context, value)?,
            },
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => ExprKind::Conditional {
                condition: self.clone_expression(context, condition)?,
                then_expr: self.clone_expression(context, then_expr)?,
                else_expr: self.clone_expression(context, else_expr)?,
            },
            ExprKind::Comma(expressions) => {
                let mut cloned = Vec::with_capacity(expressions.len());
                for expression in expressions {
                    cloned.push(self.clone_expression(context, expression)?);
                }
                ExprKind::Comma(cloned)
            }
            ExprKind::IncDec {
                target,
                delta,
                prefix,
            } => ExprKind::IncDec {
                target: self.clone_expression(context, target)?,
                delta,
                prefix,
            },
            ExprKind::Atomic {
                op,
                value_ty,
                pointer,
                value,
                expected,
            } => ExprKind::Atomic {
                op,
                value_ty,
                pointer: self.clone_expression(context, pointer)?,
                value: match value {
                    Some(value) => Some(self.clone_expression(context, value)?),
                    None => None,
                },
                expected: match expected {
                    Some(expected) => Some(self.clone_expression(context, expected)?),
                    None => None,
                },
            },
            ExprKind::AtomicFence { signal } => ExprKind::AtomicFence { signal },
            ExprKind::AtomicLockFree { size, pointer } => ExprKind::AtomicLockFree {
                size: self.clone_expression(context, size)?,
                pointer: self.clone_expression(context, pointer)?,
            },
            ExprKind::StmtExpr { .. } => {
                return Err(format!(
                    "cannot inline function containing statement expression at offset {offset}"
                ));
            }
            ExprKind::LabelAddress(_)
            | ExprKind::VaStart { .. }
            | ExprKind::VaArg { .. }
            | ExprKind::VaEnd { .. }
            | ExprKind::VaCopy { .. } => {
                return Err(format!(
                    "cannot inline function containing unsupported expression at offset {offset}"
                ));
            }
        };
        let new = self.push_expr(kind, ty, offset)?;
        context.expressions.insert(old, new);
        Ok(new)
    }
}
