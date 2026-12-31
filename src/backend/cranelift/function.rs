use super::analysis::{FunctionAnalysis, label_table_targets};
use super::emitter::{ComputedGotoDispatch, Emitter, TableDispatch};
use super::*;
use crate::opt;

#[allow(clippy::too_many_arguments)]
pub(super) fn define_function(
    frontend: &Frontend,
    program: &hir::Program,
    functions: &[Option<FuncId>],
    data_ids: &[Option<DataId>],
    module: &mut ObjectModule,
    function_id: FunctionId,
    function: &hir::Function,
    promotion: &FunctionAnalysis,
    readonly_label_tables: &HashSet<GlobalId>,
    unwind_policy: UnwindPolicy,
    abi: &'static dyn Abi,
) -> Result<Option<unwind::FunctionUnwind>, String> {
    let body = function
        .body
        .ok_or_else(|| frontend.error(function.offset, "missing function body"))?;
    let TypeKind::Function(function_type) = program.types.kind(function.ty) else {
        return Err(frontend.error(function.offset, "function has non-function type"));
    };
    let result = function_type.result;
    let id = (*functions
        .get(function_id)
        .ok_or_else(|| frontend.error(function.offset, "missing function symbol"))?)
    .ok_or_else(|| frontend.error(function.offset, "missing defined function symbol"))?;
    let function_plan = abi
        .function_plan(module, &program.types, function_type, true)
        .map_err(|message| frontend.error(function.offset, message))?;
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, id.as_u32());
    context.func.signature = function_plan.signature.clone();

    let mut label_names = Vec::new();
    collect_labels(program, body, &mut label_names);
    let mut label_scopes = HashSet::new();
    let mut active_scopes = Vec::new();
    collect_label_scopes(program, body, &mut active_scopes, &mut label_scopes);
    let mut label_depths = HashMap::new();
    collect_label_depths(program, body, 0, &mut label_depths);
    let deferred_table_indices = deferred_table_indices(
        program,
        promotion,
        body,
        &label_scopes,
        &function.parameters,
    );
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let arguments = builder.block_params(entry).to_vec();

        let mut labels = HashMap::new();
        for name in label_names {
            labels.entry(name).or_insert_with(|| builder.create_block());
        }
        let label_count = function.label_ids.len();
        let mut label_targets = vec![None; label_count];
        for (name, id) in &function.label_ids {
            let slot = id
                .checked_sub(function.label_base)
                .and_then(|id| usize::try_from(id).ok())
                .and_then(|id| label_targets.get_mut(id))
                .ok_or_else(|| "invalid label identifier".to_string())?;
            *slot = Some(
                *labels
                    .get(name)
                    .ok_or_else(|| format!("missing block for label {name}"))?,
            );
        }
        let label_targets: Vec<Block> = label_targets
            .into_iter()
            .collect::<Option<_>>()
            .ok_or_else(|| "label identifiers are not contiguous".to_string())?;

        // Tables proven read-only can dispatch on the table index directly,
        // avoiding the load of a synthetic label id at each computed goto.
        let mut table_dispatches = HashMap::new();
        let mut table_globals = promotion
            .safe_table_uses
            .iter()
            .copied()
            .collect::<Vec<_>>();
        table_globals.sort_unstable();
        for global in table_globals {
            if !readonly_label_tables.contains(&global) {
                continue;
            }
            let Some(targets) =
                label_table_targets(program, global, &label_targets, function.label_base)
            else {
                continue;
            };
            let block = builder.create_block();
            let index = builder.declare_var(types::I32);
            let zero = builder.ins().iconst(types::I32, 0);
            builder.def_var(index, zero);
            table_dispatches.insert(
                global,
                TableDispatch {
                    block,
                    index,
                    targets,
                    deferred_index: deferred_table_indices.get(&global).copied(),
                },
            );
        }

        let mem_flags = MemFlagsData::new();
        let target = module.target_config();
        let mut emitter = Emitter {
            frontend,
            program,
            functions,
            data_ids,
            module,
            builder,
            slots: HashMap::new(),
            variables: HashMap::new(),
            local_bounds: HashMap::new(),
            computed_goto: None,
            table_dispatches,
            generic_computed_goto_used: false,
            mem_flags,
            current: Some(entry),
            terminated: false,
            break_targets: Vec::new(),
            continue_targets: Vec::new(),
            break_scope_depths: Vec::new(),
            continue_scope_depths: Vec::new(),
            labels,
            label_depths,
            label_scopes,
            lexical_scopes: Vec::new(),
            scoped_locals: Vec::new(),
            label_targets,
            label_base: function.label_base,
            abi,
            result_plan: function_plan.result.clone(),
            variadic: function_plan.variadic.clone(),
            result: function_type.result,
            return_pointer: None,
            function_id,
            variadic_save_area: None,
            variadic_thunk_counter: 0,
        };

        if promotion.computed_goto {
            let block = emitter.new_block();
            let trap = emitter.new_block();
            let index = emitter.builder.declare_var(types::I32);
            let zero = emitter.builder.ins().iconst(types::I32, 0);
            emitter.builder.def_var(index, zero);
            emitter.computed_goto = Some(ComputedGotoDispatch { block, index, trap });
        }

        for &local in &promotion.declared {
            if promotion.address_taken.contains(&local) {
                continue;
            }
            let local_data = &program.locals[local];
            let ir_ty = abi
                .scalar_type(emitter.module, &program.types, local_data.ty)
                .map_err(|message| frontend.error(local_data.offset, message))?;
            let variable = emitter.builder.declare_var(ir_ty);
            emitter.variables.insert(local, variable);
        }
        let mut vla_locals = Vec::new();
        if let Some(body) = function.body {
            collect_vla_locals(program, body, &mut vla_locals);
        }
        for local in vla_locals {
            let slot = emitter.slot_for(local)?;
            let pointer_ty = emitter.ptr_ty();
            let address = emitter.builder.ins().stack_addr(pointer_ty, slot, 0);
            let zero = emitter.builder.ins().iconst(pointer_ty, 0);
            emitter
                .builder
                .ins()
                .store(emitter.mem_flags, zero, address, 0);
        }

        let mut argument_index = usize::from(function_plan.sret);
        if function_plan.sret {
            emitter.return_pointer = Some(*arguments.first().ok_or_else(|| {
                "aggregate-returning function is missing its return pointer".to_string()
            })?);
        }
        for (local, plan) in function.parameters.iter().zip(&function_plan.parameters) {
            let ty = program.locals[*local].ty;
            if let Some(variable) = emitter.variables.get(local).copied() {
                if !matches!(plan, ValuePlan::Scalar) {
                    return Err(frontend.error(
                        program.locals[*local].offset,
                        "internal error: promoted parameter is not passed as a scalar",
                    ));
                }
                let value = *arguments
                    .get(argument_index)
                    .ok_or_else(|| "function is missing a parameter value".to_string())?;
                emitter.define_variable(variable, ty, value)?;
                argument_index += 1;
                continue;
            }
            let slot = emitter.slot_for(*local)?;
            let ptr_type = emitter.ptr_ty();
            let address = emitter.builder.ins().stack_addr(ptr_type, slot, 0);
            let parameter_volatile = emitter.program.types.qualifiers(ty).is_volatile;
            match plan {
                ValuePlan::Scalar => {
                    let value = *arguments
                        .get(argument_index)
                        .ok_or_else(|| "function is missing a parameter value".to_string())?;
                    emitter.store_at(address, 0, ty, value)?;
                    argument_index += 1;
                }
                ValuePlan::Direct { parts, .. } => {
                    for part in parts {
                        let value = *arguments.get(argument_index).ok_or_else(|| {
                            "function is missing an aggregate parameter value".to_string()
                        })?;
                        emitter.store_aggregate_part(address, part, value, parameter_volatile)?;
                        argument_index += 1;
                    }
                }
                ValuePlan::Indirect { size } => {
                    let value = *arguments.get(argument_index).ok_or_else(|| {
                        "function is missing an indirect parameter value".to_string()
                    })?;
                    emitter.copy_bytes_with_flags(
                        address,
                        0,
                        value,
                        0,
                        *size,
                        parameter_volatile,
                    )?;
                    argument_index += 1;
                }
                ValuePlan::Stack { size, padding, .. } => {
                    if *padding > 0 {
                        arguments.get(argument_index).ok_or_else(|| {
                            "function is missing an aggregate-alignment parameter".to_string()
                        })?;
                        argument_index += 1;
                    }
                    let value = *arguments.get(argument_index).ok_or_else(|| {
                        "function is missing a stack aggregate parameter".to_string()
                    })?;
                    emitter.copy_bytes_with_flags(
                        address,
                        0,
                        value,
                        0,
                        *size,
                        parameter_volatile,
                    )?;
                    argument_index += 1;
                }
            }
        }
        if let Some(variadic) = &function_plan.variadic {
            let ptr_type = emitter.ptr_ty();
            match variadic {
                VariadicProloguePlan::WindowsX64 { spills, .. } => {
                    let frame = emitter.builder.ins().get_frame_pointer(ptr_type);
                    for spill in spills {
                        let value = *arguments.get(spill.argument_index).ok_or_else(|| {
                            "variadic function is missing a register-slot parameter".to_string()
                        })?;
                        let displacement = i64::try_from(spill.displacement)
                            .map_err(|_| "variadic spill area is too large".to_string())?;
                        let displacement = emitter.builder.ins().iconst(ptr_type, displacement);
                        let home = emitter.builder.ins().iadd(frame, displacement);
                        emitter
                            .builder
                            .ins()
                            .store(emitter.mem_flags, value, home, 0);
                    }
                }
                VariadicProloguePlan::SystemVX64 {
                    save_area_size,
                    save_area_align,
                    spills,
                    ..
                } => {
                    let size = u32::try_from(*save_area_size)
                        .map_err(|_| "variadic register-save area is too large".to_string())?;
                    let alignment = (*save_area_align).clamp(1, 16).trailing_zeros() as u8;
                    let slot = emitter.builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        size,
                        alignment,
                    ));
                    let save_area = emitter.builder.ins().stack_addr(ptr_type, slot, 0);
                    for spill in spills {
                        let value = *arguments.get(spill.argument_index).ok_or_else(|| {
                            "variadic function is missing a register-slot parameter".to_string()
                        })?;
                        let displacement = i32::try_from(spill.displacement)
                            .map_err(|_| "variadic spill offset is too large".to_string())?;
                        emitter.builder.ins().store(
                            emitter.mem_flags,
                            value,
                            save_area,
                            displacement,
                        );
                    }
                    emitter.variadic_save_area = Some(save_area);
                }
            }
        }

        emitter.compute_local_bounds(&promotion.local_writes, &promotion.local_write_invalid);
        emitter.statement(body)?;
        emitter.finish(function, result)?;
        emitter.finish_computed_goto()?;
        emitter.builder.seal_all_blocks();
        emitter.builder.finalize(target);
        cleanup::eliminate_dead_block_params(&mut context.func);
    }
    module.define_function(id, &mut context).map_err(|error| {
        frontend.error(
            function.offset,
            format!("cannot generate {}: {error}", function.name),
        )
    })?;
    let compiled = context
        .compiled_code()
        .ok_or_else(|| frontend.error(function.offset, "Cranelift produced no machine code"))?;
    unwind::function_unwind(unwind_policy, module.isa(), id, compiled)
        .map_err(|message| frontend.error(function.offset, message))
}

fn collect_labels(program: &hir::Program, statement: StmtId, labels: &mut Vec<String>) {
    match &program.stmt(statement).kind {
        StmtKind::Block(statements) => {
            for statement in statements {
                collect_labels(program, *statement, labels);
            }
        }
        StmtKind::Decl(_)
        | StmtKind::Expr(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Return(_)
        | StmtKind::Empty
        | StmtKind::Goto(_)
        | StmtKind::ComputedGoto(_) => {}
        StmtKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_labels(program, *then_branch, labels);
            if let Some(else_branch) = else_branch {
                collect_labels(program, *else_branch, labels);
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_labels(program, *body, labels)
        }
        StmtKind::For { init, body, .. } => {
            if let Some(init) = init {
                collect_labels(program, *init, labels);
            }
            collect_labels(program, *body, labels);
        }
        StmtKind::Switch { body, .. } => collect_labels(program, *body, labels),
        StmtKind::Label(name) => labels.push(name.clone()),
    }
}

fn collect_label_scopes(
    program: &hir::Program,
    statement: StmtId,
    active: &mut Vec<StmtId>,
    scopes: &mut HashSet<StmtId>,
) {
    match &program.stmt(statement).kind {
        StmtKind::Block(statements) => {
            active.push(statement);
            for &child in statements {
                collect_label_scopes(program, child, active, scopes);
            }
            active.pop();
        }
        StmtKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_label_scopes(program, *then_branch, active, scopes);
            if let Some(else_branch) = else_branch {
                collect_label_scopes(program, *else_branch, active, scopes);
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_label_scopes(program, *body, active, scopes);
        }
        StmtKind::For { init, body, .. } => {
            active.push(statement);
            if let Some(init) = init {
                collect_label_scopes(program, *init, active, scopes);
            }
            collect_label_scopes(program, *body, active, scopes);
            active.pop();
        }
        StmtKind::Switch { body, .. } => {
            collect_label_scopes(program, *body, active, scopes);
        }
        StmtKind::Label(name) => {
            if name.starts_with(opt::INLINE_END_LABEL_PREFIX) {
                // Synthetic inline labels are only direct goto targets, so
                // they do not need protection from computed gotos. Direct
                // gotos use the target's lexical depth instead.
            } else {
                scopes.extend(active.iter().copied());
            }
        }
        StmtKind::Decl(_)
        | StmtKind::Expr(_)
        | StmtKind::Goto(_)
        | StmtKind::ComputedGoto(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Return(_)
        | StmtKind::Empty => {}
    }
}

fn collect_label_depths(
    program: &hir::Program,
    statement: StmtId,
    depth: usize,
    depths: &mut HashMap<String, usize>,
) {
    match &program.stmt(statement).kind {
        StmtKind::Block(statements) => {
            for &child in statements {
                collect_label_depths(program, child, depth + 1, depths);
            }
        }
        StmtKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_label_depths(program, *then_branch, depth, depths);
            if let Some(else_branch) = else_branch {
                collect_label_depths(program, *else_branch, depth, depths);
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_label_depths(program, *body, depth, depths);
        }
        StmtKind::For { init, body, .. } => {
            if let Some(init) = init {
                collect_label_depths(program, *init, depth + 1, depths);
            }
            collect_label_depths(program, *body, depth + 1, depths);
        }
        StmtKind::Switch { body, .. } => {
            collect_label_depths(program, *body, depth, depths);
        }
        StmtKind::Label(name) => {
            depths.insert(name.clone(), depth);
        }
        StmtKind::Decl(_)
        | StmtKind::Expr(_)
        | StmtKind::Goto(_)
        | StmtKind::ComputedGoto(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Return(_)
        | StmtKind::Empty => {}
    }
}

fn collect_protected_locals(
    program: &hir::Program,
    statement: StmtId,
    active: &mut Vec<StmtId>,
    label_scopes: &HashSet<StmtId>,
    protected: &mut HashSet<LocalId>,
) {
    match &program.stmt(statement).kind {
        StmtKind::Block(statements) => {
            active.push(statement);
            for &child in statements {
                collect_protected_locals(program, child, active, label_scopes, protected);
            }
            active.pop();
        }
        StmtKind::Decl(declarations) => {
            if active
                .last()
                .is_some_and(|scope| label_scopes.contains(scope))
            {
                protected.extend(declarations.iter().map(|(local, _)| *local));
            }
        }
        StmtKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_protected_locals(program, *then_branch, active, label_scopes, protected);
            if let Some(else_branch) = else_branch {
                collect_protected_locals(program, *else_branch, active, label_scopes, protected);
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_protected_locals(program, *body, active, label_scopes, protected);
        }
        StmtKind::For { init, body, .. } => {
            active.push(statement);
            if let Some(init) = init {
                collect_protected_locals(program, *init, active, label_scopes, protected);
            }
            collect_protected_locals(program, *body, active, label_scopes, protected);
            active.pop();
        }
        StmtKind::Switch { body, .. } => {
            collect_protected_locals(program, *body, active, label_scopes, protected);
        }
        StmtKind::Expr(_)
        | StmtKind::Label(_)
        | StmtKind::Goto(_)
        | StmtKind::ComputedGoto(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Return(_)
        | StmtKind::Empty => {}
    }
}

fn deferred_index_expression(
    program: &hir::Program,
    expression: ExprId,
    promoted: &HashSet<LocalId>,
    protected: &HashSet<LocalId>,
) -> bool {
    match &program.expr(expression).kind {
        hir::ExprKind::Int(_) => true,
        hir::ExprKind::Local(local) => {
            protected.contains(local)
                && promoted.contains(local)
                && program.types.is_integer(program.locals[*local].ty)
        }
        hir::ExprKind::Cast(inner) => {
            deferred_index_expression(program, *inner, promoted, protected)
        }
        hir::ExprKind::Unary { op, operand } => {
            matches!(
                op,
                UnaryOp::Plus | UnaryOp::Negate | UnaryOp::BitNot | UnaryOp::LogicalNot
            ) && deferred_index_expression(program, *operand, promoted, protected)
        }
        hir::ExprKind::Binary { op, left, right } => {
            matches!(
                op,
                BinaryOp::Add
                    | BinaryOp::Subtract
                    | BinaryOp::Multiply
                    | BinaryOp::ShiftLeft
                    | BinaryOp::ShiftRight
                    | BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual
                    | BinaryOp::Equal
                    | BinaryOp::NotEqual
                    | BinaryOp::BitAnd
                    | BinaryOp::BitOr
                    | BinaryOp::BitXor
            ) && deferred_index_expression(program, *left, promoted, protected)
                && deferred_index_expression(program, *right, promoted, protected)
        }
        _ => false,
    }
}

fn expressions_equivalent(program: &hir::Program, left: ExprId, right: ExprId) -> bool {
    if left == right {
        return true;
    }
    let left_node = program.expr(left);
    let right_node = program.expr(right);
    if left_node.ty != right_node.ty {
        return false;
    }
    match (&left_node.kind, &right_node.kind) {
        (hir::ExprKind::Int(a), hir::ExprKind::Int(b)) => a == b,
        (hir::ExprKind::Local(a), hir::ExprKind::Local(b)) => a == b,
        (hir::ExprKind::Cast(a), hir::ExprKind::Cast(b)) => expressions_equivalent(program, *a, *b),
        (
            hir::ExprKind::Unary {
                op: left_op,
                operand: left_operand,
            },
            hir::ExprKind::Unary {
                op: right_op,
                operand: right_operand,
            },
        ) => left_op == right_op && expressions_equivalent(program, *left_operand, *right_operand),
        (
            hir::ExprKind::Binary {
                op: left_op,
                left: left_left,
                right: left_right,
            },
            hir::ExprKind::Binary {
                op: right_op,
                left: right_left,
                right: right_right,
            },
        ) => {
            left_op == right_op
                && expressions_equivalent(program, *left_left, *right_left)
                && expressions_equivalent(program, *left_right, *right_right)
        }
        _ => false,
    }
}

fn deferred_table_indices(
    program: &hir::Program,
    promotion: &FunctionAnalysis,
    body: StmtId,
    label_scopes: &HashSet<StmtId>,
    parameters: &[LocalId],
) -> HashMap<GlobalId, ExprId> {
    let mut protected = parameters.iter().copied().collect::<HashSet<_>>();
    let mut active = Vec::new();
    collect_protected_locals(program, body, &mut active, label_scopes, &mut protected);
    let promoted = promotion
        .declared
        .iter()
        .copied()
        .filter(|local| !promotion.address_taken.contains(local))
        .collect::<HashSet<_>>();
    let mut deferred = HashMap::new();
    for (global, uses) in &promotion.table_dispatch_uses {
        let Some(&first) = uses.first() else {
            continue;
        };
        if !deferred_index_expression(program, first, &promoted, &protected) {
            continue;
        }
        if uses
            .iter()
            .all(|&expression| expressions_equivalent(program, first, expression))
        {
            deferred.insert(*global, first);
        }
    }
    deferred
}

fn collect_vla_locals(program: &hir::Program, statement: StmtId, out: &mut Vec<LocalId>) {
    match &program.stmt(statement).kind {
        hir::StmtKind::Block(statements) => {
            for statement in statements {
                collect_vla_locals(program, *statement, out);
            }
        }
        hir::StmtKind::Decl(declarations) => {
            for (local, _) in declarations {
                if program.locals[*local].vla.is_some() && !out.contains(local) {
                    out.push(*local);
                }
            }
        }
        hir::StmtKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_vla_locals(program, *then_branch, out);
            if let Some(else_branch) = else_branch {
                collect_vla_locals(program, *else_branch, out);
            }
        }
        hir::StmtKind::While { body, .. } | hir::StmtKind::DoWhile { body, .. } => {
            collect_vla_locals(program, *body, out);
        }
        hir::StmtKind::For { init, body, .. } => {
            if let Some(init) = init {
                collect_vla_locals(program, *init, out);
            }
            collect_vla_locals(program, *body, out);
        }
        hir::StmtKind::Switch { body, .. } => collect_vla_locals(program, *body, out),
        hir::StmtKind::Expr(_)
        | hir::StmtKind::Label(_)
        | hir::StmtKind::Goto(_)
        | hir::StmtKind::ComputedGoto(_)
        | hir::StmtKind::Break
        | hir::StmtKind::Continue
        | hir::StmtKind::Return(_)
        | hir::StmtKind::Empty => {}
    }
}
