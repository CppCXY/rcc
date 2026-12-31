use super::*;
use crate::ir;

/// Per-function facts gathered before lowering: scalar locals that may stay in
/// SSA, their recorded writes for range analysis, computed-goto usage and
/// dispatch indices, and global accesses used to prove label tables immutable.
pub(super) struct FunctionAnalysis {
    pub(super) declared: Vec<LocalId>,
    pub(super) address_taken: HashSet<LocalId>,
    pub(super) computed_goto: bool,
    pub(super) safe_table_uses: HashSet<GlobalId>,
    pub(super) other_global_uses: HashSet<GlobalId>,
    /// Values written to promoted scalar locals. Used to derive conservative
    /// non-negative bounds that survive through local variables.
    pub(super) local_writes: HashMap<LocalId, Vec<ExprId>>,
    pub(super) local_write_invalid: HashSet<LocalId>,
    /// Index expressions used by recognized computed-goto table dispatches.
    pub(super) table_dispatch_uses: HashMap<GlobalId, Vec<ExprId>>,
}

pub(super) fn label_table_dispatch(
    program: &hir::Program,
    expression: ExprId,
) -> Option<(GlobalId, ExprId)> {
    let hir::ExprKind::Index { base, index } = &program.expr(expression).kind else {
        return None;
    };
    let hir::ExprKind::Decay(inner) = &program.expr(*base).kind else {
        return None;
    };
    let hir::ExprKind::Global(global) = &program.expr(*inner).kind else {
        return None;
    };
    Some((*global, *index))
}

fn local_can_be_promoted(types: &ir::types::TypeTable, local: &hir::Local) -> bool {
    local.storage == LocalStorage::Stack
        && !types.qualifiers(local.ty).is_volatile
        && !types.qualifiers(local.ty).is_atomic
        && (types.is_integer(local.ty)
            || types.is_pointer(local.ty)
            || matches!(types.kind(local.ty), TypeKind::Float | TypeKind::Double))
}

fn scalar_initializer_value(
    program: &hir::Program,
    local: LocalId,
    initializer: &Initializer,
) -> Option<ExprId> {
    if initializer.ops.len() != 1 {
        return None;
    }
    let expected = program.locals[local].ty;
    match &initializer.ops[0] {
        InitOp::Store {
            offset: 0,
            ty,
            value,
        }
        | InitOp::Copy {
            offset: 0,
            ty,
            value,
        } if *ty == expected => Some(*value),
        _ => None,
    }
}

fn assigned_local(program: &hir::Program, expression: ExprId) -> Option<LocalId> {
    match &program.expr(expression).kind {
        hir::ExprKind::Local(local) => Some(*local),
        hir::ExprKind::Cast(inner) => assigned_local(program, *inner),
        hir::ExprKind::Comma(expressions) => assigned_local(program, *expressions.last()?),
        _ => None,
    }
}

pub(super) fn analyze_function(
    program: &hir::Program,
    function: &hir::Function,
) -> FunctionAnalysis {
    enum Task {
        Statement(StmtId),
        Expression(ExprId),
        Address(ExprId),
    }

    let mut promotion = FunctionAnalysis {
        declared: Vec::new(),
        address_taken: HashSet::new(),
        computed_goto: false,
        safe_table_uses: HashSet::new(),
        other_global_uses: HashSet::new(),
        local_writes: HashMap::new(),
        local_write_invalid: HashSet::new(),
        table_dispatch_uses: HashMap::new(),
    };
    let mut declared = HashSet::new();
    for &local in &function.parameters {
        if local_can_be_promoted(&program.types, &program.locals[local]) && declared.insert(local) {
            promotion.declared.push(local);
        }
        // A parameter starts with a value chosen by the caller, so treating
        // later writes as the only possible values would be unsound.
        promotion.local_write_invalid.insert(local);
    }

    let Some(body) = function.body else {
        return promotion;
    };
    let mut statements = HashSet::new();
    let mut expressions = HashSet::new();
    let mut addresses = HashSet::new();
    let mut tasks = vec![Task::Statement(body)];
    while let Some(task) = tasks.pop() {
        match task {
            Task::Statement(id) => {
                if !statements.insert(id) {
                    continue;
                }
                match &program.stmt(id).kind {
                    StmtKind::Block(statements) => {
                        for &statement in statements {
                            tasks.push(Task::Statement(statement));
                        }
                    }
                    StmtKind::Decl(declarations) => {
                        for (local, initializer) in declarations {
                            if local_can_be_promoted(&program.types, &program.locals[*local])
                                && declared.insert(*local)
                            {
                                promotion.declared.push(*local);
                            }
                            if let Some(initializer) = initializer {
                                if local_can_be_promoted(&program.types, &program.locals[*local]) {
                                    if let Some(value) =
                                        scalar_initializer_value(program, *local, initializer)
                                    {
                                        promotion
                                            .local_writes
                                            .entry(*local)
                                            .or_default()
                                            .push(value);
                                    } else {
                                        promotion.local_write_invalid.insert(*local);
                                    }
                                }
                                for op in &initializer.ops {
                                    match op {
                                        InitOp::Store { value, .. }
                                        | InitOp::Copy { value, .. }
                                        | InitOp::BitField { value, .. } => {
                                            tasks.push(Task::Expression(*value));
                                        }
                                        InitOp::Bytes { .. } => {}
                                    }
                                }
                            }
                        }
                    }
                    StmtKind::Expr(expression) => {
                        tasks.push(Task::Expression(*expression));
                    }
                    StmtKind::ComputedGoto(expression) => {
                        promotion.computed_goto = true;
                        if let Some((global, index)) = label_table_dispatch(program, *expression) {
                            promotion.safe_table_uses.insert(global);
                            promotion
                                .table_dispatch_uses
                                .entry(global)
                                .or_default()
                                .push(index);
                            tasks.push(Task::Expression(index));
                        } else {
                            tasks.push(Task::Expression(*expression));
                        }
                    }
                    StmtKind::If {
                        condition,
                        then_branch,
                        else_branch,
                    } => {
                        tasks.push(Task::Expression(*condition));
                        tasks.push(Task::Statement(*then_branch));
                        if let Some(else_branch) = else_branch {
                            tasks.push(Task::Statement(*else_branch));
                        }
                    }
                    StmtKind::While { condition, body } | StmtKind::DoWhile { body, condition } => {
                        tasks.push(Task::Expression(*condition));
                        tasks.push(Task::Statement(*body));
                    }
                    StmtKind::For {
                        init,
                        condition,
                        step,
                        body,
                    } => {
                        if let Some(init) = init {
                            tasks.push(Task::Statement(*init));
                        }
                        if let Some(condition) = condition {
                            tasks.push(Task::Expression(*condition));
                        }
                        if let Some(step) = step {
                            tasks.push(Task::Expression(*step));
                        }
                        tasks.push(Task::Statement(*body));
                    }
                    StmtKind::Switch { value, body, .. } => {
                        tasks.push(Task::Expression(*value));
                        tasks.push(Task::Statement(*body));
                    }
                    StmtKind::Return(Some(value)) => {
                        tasks.push(Task::Expression(*value));
                    }
                    StmtKind::Return(None)
                    | StmtKind::Label(_)
                    | StmtKind::Goto(_)
                    | StmtKind::Break
                    | StmtKind::Continue
                    | StmtKind::Empty => {}
                }
            }
            Task::Expression(id) => {
                if !expressions.insert(id) {
                    continue;
                }
                match &program.expr(id).kind {
                    hir::ExprKind::Global(global) => {
                        promotion.other_global_uses.insert(*global);
                    }
                    hir::ExprKind::Int(_)
                    | hir::ExprKind::Float(_)
                    | hir::ExprKind::Local(_)
                    | hir::ExprKind::Function(_)
                    | hir::ExprKind::String(_)
                    | hir::ExprKind::LabelAddress(_) => {}
                    hir::ExprKind::Decay(inner) | hir::ExprKind::AddressOf(inner) => {
                        tasks.push(Task::Address(*inner));
                    }
                    hir::ExprKind::Deref(inner)
                    | hir::ExprKind::Cast(inner)
                    | hir::ExprKind::Rvalue(inner) => {
                        tasks.push(Task::Expression(*inner));
                    }
                    hir::ExprKind::Member { base, .. } => {
                        tasks.push(Task::Expression(*base));
                    }
                    hir::ExprKind::Index { base, index } => {
                        tasks.push(Task::Expression(*base));
                        tasks.push(Task::Expression(*index));
                    }
                    hir::ExprKind::Call { callee, arguments } => {
                        tasks.push(Task::Expression(*callee));
                        for &argument in arguments {
                            tasks.push(Task::Expression(argument));
                        }
                    }
                    hir::ExprKind::Atomic {
                        pointer,
                        value,
                        expected,
                        ..
                    } => {
                        tasks.push(Task::Expression(*pointer));
                        if let Some(value) = value {
                            tasks.push(Task::Expression(*value));
                        }
                        if let Some(expected) = expected {
                            tasks.push(Task::Expression(*expected));
                        }
                    }
                    hir::ExprKind::AtomicFence { .. } => {}
                    hir::ExprKind::AtomicLockFree { size, pointer } => {
                        tasks.push(Task::Expression(*size));
                        tasks.push(Task::Expression(*pointer));
                    }
                    hir::ExprKind::StmtExpr { block, value } => {
                        tasks.push(Task::Statement(*block));
                        if let Some(value) = value {
                            tasks.push(Task::Expression(*value));
                        }
                    }
                    hir::ExprKind::Unary { operand, .. } => {
                        tasks.push(Task::Expression(*operand));
                    }
                    hir::ExprKind::Binary { left, right, .. } => {
                        tasks.push(Task::Expression(*left));
                        tasks.push(Task::Expression(*right));
                    }
                    hir::ExprKind::Assign {
                        op, target, value, ..
                    } => {
                        if let hir::ExprKind::Local(local) = program.expr(*target).kind {
                            if op.is_none() {
                                promotion
                                    .local_writes
                                    .entry(local)
                                    .or_default()
                                    .push(*value);
                            } else {
                                promotion.local_write_invalid.insert(local);
                            }
                        } else if let Some(local) = assigned_local(program, *target) {
                            promotion.local_write_invalid.insert(local);
                        }
                        tasks.push(Task::Expression(*target));
                        tasks.push(Task::Expression(*value));
                    }
                    hir::ExprKind::Conditional {
                        condition,
                        then_expr,
                        else_expr,
                    } => {
                        tasks.push(Task::Expression(*condition));
                        tasks.push(Task::Expression(*then_expr));
                        tasks.push(Task::Expression(*else_expr));
                    }
                    hir::ExprKind::Comma(expressions) => {
                        for &expression in expressions {
                            tasks.push(Task::Expression(expression));
                        }
                    }
                    hir::ExprKind::IncDec { target, .. } => {
                        if let Some(local) = assigned_local(program, *target) {
                            promotion.local_write_invalid.insert(local);
                        }
                        tasks.push(Task::Expression(*target));
                    }
                    hir::ExprKind::VaStart { list }
                    | hir::ExprKind::VaArg { list }
                    | hir::ExprKind::VaEnd { list } => {
                        tasks.push(Task::Expression(*list));
                    }
                    hir::ExprKind::VaCopy {
                        destination,
                        source,
                    } => {
                        tasks.push(Task::Expression(*destination));
                        tasks.push(Task::Expression(*source));
                    }
                }
            }
            Task::Address(id) => {
                if !addresses.insert(id) {
                    continue;
                }
                match &program.expr(id).kind {
                    hir::ExprKind::Local(local) => {
                        promotion.address_taken.insert(*local);
                    }
                    hir::ExprKind::Member { base, .. } => {
                        tasks.push(Task::Address(*base));
                    }
                    hir::ExprKind::Index { base, index } => {
                        if matches!(
                            program.types.kind(program.expr(*base).ty),
                            TypeKind::Array(_, _)
                        ) {
                            tasks.push(Task::Address(*base));
                        } else {
                            tasks.push(Task::Expression(*base));
                        }
                        tasks.push(Task::Expression(*index));
                    }
                    hir::ExprKind::Decay(inner)
                    | hir::ExprKind::AddressOf(inner)
                    | hir::ExprKind::Cast(inner) => {
                        tasks.push(Task::Address(*inner));
                    }
                    hir::ExprKind::Deref(inner) => {
                        tasks.push(Task::Expression(*inner));
                    }
                    _ => tasks.push(Task::Expression(id)),
                }
            }
        }
    }
    promotion
}

/// Finds internal static arrays of label addresses whose every reference in
/// the program is a read-only computed-goto table. Any other reference could
/// expose or mutate the table, so those tables keep the label-id path.
pub(super) fn readonly_label_tables(
    program: &hir::Program,
    promotions: &[Option<FunctionAnalysis>],
) -> HashSet<GlobalId> {
    let mut candidates = HashSet::new();
    for (id, global) in program.globals.iter().enumerate() {
        if !global.is_static || !global.defined {
            continue;
        }
        let Some(init) = &global.init else {
            continue;
        };
        if !init.relocations.is_empty() {
            continue;
        }
        let TypeKind::Array(element, Some(length)) = program.types.kind(global.ty).clone() else {
            continue;
        };
        if !program.types.is_pointer(element) || program.types.size_of(element) != Some(8) {
            continue;
        }
        if program.types.qualifiers(global.ty).is_volatile
            || program.types.qualifiers(element).is_volatile
        {
            continue;
        }
        let Some(size) = length.checked_mul(8) else {
            continue;
        };
        if init.bytes.len() < size {
            continue;
        }
        candidates.insert(id);
    }
    if candidates.is_empty() {
        return candidates;
    }
    let mut escaped = HashSet::new();
    for global in &program.globals {
        let Some(init) = &global.init else {
            continue;
        };
        for relocation in &init.relocations {
            if let RelocTarget::Global(target) = &relocation.target
                && candidates.contains(target)
            {
                escaped.insert(*target);
            }
        }
    }
    let mut safe = HashSet::new();
    for promotion in promotions.iter().flatten() {
        for global in &promotion.safe_table_uses {
            if candidates.contains(global) {
                safe.insert(*global);
            }
        }
        for global in &promotion.other_global_uses {
            if candidates.contains(global) {
                escaped.insert(*global);
            }
        }
    }
    safe.retain(|global| !escaped.contains(global));
    safe
}

/// Converts a compile-time label-address table into branch targets for the
/// current function. Returns `None` if an entry is not a label of this function.
pub(super) fn label_table_targets(
    program: &hir::Program,
    global_id: GlobalId,
    label_targets: &[Block],
    label_base: u64,
) -> Option<Vec<Block>> {
    const MAX_ENTRIES: usize = 65536;
    let global = program.globals.get(global_id)?;
    let init = global.init.as_ref()?;
    if !init.relocations.is_empty() {
        return None;
    }
    let TypeKind::Array(element, Some(length)) = program.types.kind(global.ty).clone() else {
        return None;
    };
    if length == 0 || length > MAX_ENTRIES {
        return None;
    }
    if !program.types.is_pointer(element) || program.types.size_of(element) != Some(8) {
        return None;
    }
    let mut targets = Vec::with_capacity(length);
    for index in 0..length {
        let start = index.checked_mul(8)?;
        let bytes = init.bytes.get(start..start.checked_add(8)?)?;
        let raw = u64::from_le_bytes(bytes.try_into().ok()?);
        let local = raw.checked_sub(label_base)?;
        let target = *label_targets.get(usize::try_from(local).ok()?)?;
        targets.push(target);
    }
    Some(targets)
}
