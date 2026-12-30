use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::{
    self, Block, InstBuilder, JumpTableData, MemFlagsData, StackSlot, StackSlotData, StackSlotKind,
    TrapCode, UserFuncName, Value,
    condcodes::{FloatCC, IntCC},
    types,
};
use cranelift_codegen::settings::Configurable;
use cranelift_codegen::{isa, settings};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::frontend::Frontend;
use crate::ir::types::{TypeId, TypeKind};
use crate::ir::{
    self as hir, BinaryOp, Expr, ExprId, FunctionId, GlobalId, InitOp, Initializer, LocalId,
    LocalStorage, RelocTarget, StmtId, StmtKind, UnaryOp,
};

use super::abi::{
    self, Abi, CallArgumentKind, HiddenArgument, VaArgPart, VaArgPlan, VaClass, ValuePart,
    ValuePlan, VariadicCallPlan, VariadicProloguePlan,
};
use super::unwind::{self, UnwindPolicy};
use super::{Backend, Options};

pub struct CraneliftBackend;

impl Backend for CraneliftBackend {
    fn name(&self) -> &'static str {
        "cranelift"
    }

    fn emit_object(
        &self,
        frontend: &Frontend,
        program: &hir::Program,
        options: &Options,
    ) -> Result<Vec<u8>, String> {
        object(frontend, program, options)
    }
}

fn object(
    frontend: &Frontend,
    program: &hir::Program,
    options: &Options,
) -> Result<Vec<u8>, String> {
    if options.target.is_empty() {
        return Err("the platform layer did not select a backend target".into());
    }
    let abi = abi::lookup(options.abi)?;
    let mut flags = settings::builder();
    let unwind_info = options.unwind.enabled().to_string();
    flags
        .set("unwind_info", &unwind_info)
        .map_err(|error| format!("cannot enable unwind info: {error}"))?;
    flags
        .set("opt_level", &options.opt_level)
        .map_err(|error| format!("invalid optimization level: {error}"))?;
    if abi.frame_pointer_required() {
        flags
            .set("preserve_frame_pointers", "true")
            .map_err(|error| format!("cannot preserve frame pointers: {error}"))?;
    }
    if abi.pinned_register_required() {
        flags
            .set("enable_pinned_reg", "true")
            .map_err(|error| format!("cannot enable the ABI scratch register: {error}"))?;
    }
    let isa = isa::lookup_by_name(&options.target)
        .map_err(|error| format!("cannot select target: {error}"))?
        .finish(settings::Flags::new(flags))
        .map_err(|error| format!("cannot configure target: {error}"))?;
    let mut builder = ObjectBuilder::new(isa, "rcc", default_libcall_names())
        .map_err(|error| format!("cannot create object builder: {error}"))?;
    if options.unwind == UnwindPolicy::SystemVEhFrame {
        builder.unwind_info(true);
    }
    let mut module = ObjectModule::new(builder);
    if module.target_config().default_call_conv != abi.default_call_conv() {
        return Err(format!(
            "Cranelift selected calling convention {:?}, but the target ABI requires {:?}",
            module.target_config().default_call_conv,
            abi.default_call_conv()
        ));
    }

    let mut function_ids = Vec::with_capacity(program.functions.len());
    for function in &program.functions {
        let TypeKind::Function(function_type) = program.types.kind(function.ty) else {
            return Err(frontend.error(
                function.offset,
                format!("{} has a non-function type", function.name),
            ));
        };
        let function_plan = abi
            .function_plan(
                &module,
                &program.types,
                function_type,
                function.body.is_some(),
            )
            .map_err(|message| {
                frontend.error(function.offset, format!("{}: {message}", function.name))
            })?;
        let signature = function_plan.signature;
        let linkage = if function.body.is_some() {
            if function.is_static {
                Linkage::Local
            } else {
                Linkage::Export
            }
        } else {
            Linkage::Import
        };
        let id = module
            .declare_function(&function.name, linkage, &signature)
            .map_err(|error| {
                frontend.error(
                    function.offset,
                    format!("cannot declare {}: {error}", function.name),
                )
            })?;
        function_ids.push(id);
    }

    // Declare all data objects before defining any initializer: a static initializer can
    // refer to a global declared later in the translation unit.
    let mut data_ids = Vec::with_capacity(program.globals.len());
    for global in &program.globals {
        let linkage = if global.defined {
            if global.is_static {
                Linkage::Local
            } else {
                Linkage::Export
            }
        } else {
            Linkage::Import
        };
        let id = module
            .declare_data(&global.name, linkage, true, false)
            .map_err(|error| {
                frontend.error(
                    global.offset,
                    format!("cannot declare {}: {error}", global.name),
                )
            })?;
        data_ids.push(id);
    }

    for (global_id, global) in program.globals.iter().enumerate() {
        if !global.defined {
            continue;
        }
        let size = program.types.size_of(global.ty).ok_or_else(|| {
            frontend.error(
                global.offset,
                format!("global {} has an incomplete type", global.name),
            )
        })?;
        let align = program.types.align_of(global.ty).max(1);
        let mut description = DataDescription::new();
        if let Some(initializer) = &global.init {
            let mut bytes = initializer.bytes.clone();
            bytes.resize(size, 0);
            bytes.truncate(size);
            for relocation in &initializer.relocations {
                if relocation.offset + 8 > bytes.len() {
                    return Err(frontend.error(
                        global.offset,
                        format!("relocation in {} is out of bounds", global.name),
                    ));
                }
                match &relocation.target {
                    RelocTarget::Global(target) => {
                        let target_id = data_ids[*target];
                        let symbol = module.declare_data_in_data(target_id, &mut description);
                        description.write_data_addr(
                            relocation.offset as u32,
                            symbol,
                            relocation.addend,
                        );
                    }
                    RelocTarget::Function(target) => {
                        let target_id = function_ids[*target];
                        let symbol = module.declare_func_in_data(target_id, &mut description);
                        description.write_function_addr(relocation.offset as u32, symbol);
                    }
                    RelocTarget::String(bytes) => {
                        let target_id = define_string_data(&mut module, bytes)?;
                        let symbol = module.declare_data_in_data(target_id, &mut description);
                        description.write_data_addr(
                            relocation.offset as u32,
                            symbol,
                            relocation.addend,
                        );
                    }
                }
            }
            description.define(bytes.into_boxed_slice());
        } else {
            description.define_zeroinit(size);
        }
        description.set_align(align as u64);
        module
            .define_data(data_ids[global_id], &description)
            .map_err(|error| {
                frontend.error(
                    global.offset,
                    format!("cannot emit {}: {error}", global.name),
                )
            })?;
    }

    let promotions: Vec<Option<LocalPromotion>> = program
        .functions
        .iter()
        .map(|function| {
            function
                .body
                .map(|_| analyze_local_promotion(program, function))
        })
        .collect();
    let readonly_label_tables = readonly_label_tables(program, &promotions);
    let mut unwind_records = Vec::new();
    for (function_id, function) in program.functions.iter().enumerate() {
        if function.body.is_none() {
            continue;
        }
        let promotion = promotions[function_id]
            .as_ref()
            .ok_or_else(|| frontend.error(function.offset, "missing function analysis"))?;
        if let Some(function_unwind) = define_function(
            frontend,
            program,
            &function_ids,
            &data_ids,
            &mut module,
            function_id,
            function,
            promotion,
            &readonly_label_tables,
            options.unwind,
            abi,
        )? {
            unwind_records.push(function_unwind);
        }
    }

    let mut product = module.finish();
    unwind::emit(&mut product, options.unwind, &unwind_records)?;
    product
        .emit()
        .map_err(|error| format!("cannot emit object file: {error}"))
}

fn define_string_data(module: &mut ObjectModule, bytes: &[u8]) -> Result<DataId, String> {
    let id = module
        .declare_anonymous_data(false, false)
        .map_err(|error| format!("cannot declare string data: {error}"))?;
    let mut bytes = bytes.to_vec();
    bytes.push(0);
    let mut description = DataDescription::new();
    description.define(bytes.into_boxed_slice());
    description.set_align(1);
    module
        .define_data(id, &description)
        .map_err(|error| format!("cannot emit string data: {error}"))?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
fn define_function(
    frontend: &Frontend,
    program: &hir::Program,
    functions: &[FuncId],
    data_ids: &[DataId],
    module: &mut ObjectModule,
    function_id: FunctionId,
    function: &hir::Function,
    promotion: &LocalPromotion,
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
    let id = *functions
        .get(function_id)
        .ok_or_else(|| frontend.error(function.offset, "missing function symbol"))?;
    let function_plan = abi
        .function_plan(module, &program.types, function_type, true)
        .map_err(|message| frontend.error(function.offset, message))?;
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, id.as_u32());
    context.func.signature = function_plan.signature.clone();

    let mut label_names = Vec::new();
    collect_labels(program, body, &mut label_names);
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
            computed_goto: None,
            table_dispatches,
            generic_computed_goto_used: false,
            mem_flags,
            current: Some(entry),
            terminated: false,
            break_targets: Vec::new(),
            continue_targets: Vec::new(),
            labels,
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
            let zero = emitter.zero_value(ir_ty);
            emitter.builder.def_var(variable, zero);
            emitter.variables.insert(local, variable);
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
                        emitter.store_aggregate_part(address, part, value)?;
                        argument_index += 1;
                    }
                }
                ValuePlan::Indirect { size } => {
                    let value = *arguments.get(argument_index).ok_or_else(|| {
                        "function is missing an indirect parameter value".to_string()
                    })?;
                    emitter.copy_bytes(address, 0, value, 0, *size)?;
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
                    emitter.copy_bytes(address, 0, value, 0, *size)?;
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
                    let alignment = (*save_area_align).max(1).min(16).trailing_zeros() as u8;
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

        emitter.statement(body)?;
        emitter.finish(function, result)?;
        emitter.finish_computed_goto()?;
        emitter.builder.seal_all_blocks();
        emitter.builder.finalize(target);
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

/// Per-function facts gathered before lowering: scalar locals that may stay in
/// SSA, computed-goto usage, and global accesses used to prove label tables
/// immutable.
struct LocalPromotion {
    declared: Vec<LocalId>,
    address_taken: HashSet<LocalId>,
    computed_goto: bool,
    safe_table_uses: HashSet<GlobalId>,
    other_global_uses: HashSet<GlobalId>,
}

fn label_table_dispatch(program: &hir::Program, expression: ExprId) -> Option<(GlobalId, ExprId)> {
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

fn local_can_be_promoted(types: &crate::ir::types::TypeTable, local: &hir::Local) -> bool {
    local.storage == LocalStorage::Stack
        && (types.is_integer(local.ty)
            || types.is_pointer(local.ty)
            || matches!(types.kind(local.ty), TypeKind::Float | TypeKind::Double))
}

fn analyze_local_promotion(program: &hir::Program, function: &hir::Function) -> LocalPromotion {
    enum Task {
        Statement(StmtId),
        Expression(ExprId),
        Address(ExprId),
    }

    let mut promotion = LocalPromotion {
        declared: Vec::new(),
        address_taken: HashSet::new(),
        computed_goto: false,
        safe_table_uses: HashSet::new(),
        other_global_uses: HashSet::new(),
    };
    let mut declared = HashSet::new();
    for &local in &function.parameters {
        if local_can_be_promoted(&program.types, &program.locals[local]) && declared.insert(local) {
            promotion.declared.push(local);
        }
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
                                for op in &initializer.ops {
                                    match op {
                                        InitOp::Store { value, .. }
                                        | InitOp::Copy { value, .. } => {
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
                    hir::ExprKind::Deref(inner) | hir::ExprKind::Cast(inner) => {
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
                    hir::ExprKind::Unary { operand, .. } => {
                        tasks.push(Task::Expression(*operand));
                    }
                    hir::ExprKind::Binary { left, right, .. } => {
                        tasks.push(Task::Expression(*left));
                        tasks.push(Task::Expression(*right));
                    }
                    hir::ExprKind::Assign { target, value, .. } => {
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
fn readonly_label_tables(
    program: &hir::Program,
    promotions: &[Option<LocalPromotion>],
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
            if let RelocTarget::Global(target) = &relocation.target {
                if candidates.contains(target) {
                    escaped.insert(*target);
                }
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
fn label_table_targets(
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

#[derive(Clone, Copy)]
enum LocalLocation {
    Address(Value),
    Variable(Variable),
}

#[derive(Clone, Copy)]
struct ComputedGotoDispatch {
    block: Block,
    index: Variable,
    trap: Block,
}

struct TableDispatch {
    block: Block,
    index: Variable,
    targets: Vec<Block>,
}

struct Emitter<'a, 'b> {
    frontend: &'a Frontend,
    program: &'a hir::Program,
    functions: &'a [FuncId],
    data_ids: &'a [DataId],
    module: &'a mut ObjectModule,
    builder: FunctionBuilder<'b>,
    mem_flags: MemFlagsData,
    slots: HashMap<LocalId, StackSlot>,
    variables: HashMap<LocalId, Variable>,
    computed_goto: Option<ComputedGotoDispatch>,
    table_dispatches: HashMap<GlobalId, TableDispatch>,
    generic_computed_goto_used: bool,
    current: Option<Block>,
    terminated: bool,
    break_targets: Vec<Block>,
    continue_targets: Vec<Block>,
    labels: HashMap<String, Block>,
    label_targets: Vec<Block>,
    label_base: u64,
    abi: &'static dyn Abi,
    result_plan: ValuePlan,
    variadic: Option<VariadicProloguePlan>,
    result: TypeId,
    return_pointer: Option<Value>,
    function_id: FunctionId,
    variadic_save_area: Option<Value>,
    variadic_thunk_counter: usize,
}

impl Emitter<'_, '_> {
    fn ptr_ty(&self) -> ir::Type {
        self.module.target_config().pointer_type()
    }

    fn ir_type(&self, ty: TypeId) -> Result<ir::Type, String> {
        self.abi.scalar_type(self.module, &self.program.types, ty)
    }

    fn new_block(&mut self) -> Block {
        self.builder.create_block()
    }

    fn switch_to(&mut self, block: Block) {
        if self.current == Some(block) {
            if self.terminated {
                self.builder.switch_to_block(block);
                self.terminated = false;
            }
            return;
        }
        if !self.terminated {
            self.builder.ins().jump(block, &[]);
        }
        self.builder.switch_to_block(block);
        self.current = Some(block);
        self.terminated = false;
    }

    fn jump_to(&mut self, block: Block) {
        if self.terminated {
            return;
        }
        self.builder.ins().jump(block, &[]);
        self.terminated = true;
    }

    fn ensure_open(&mut self) {
        if self.terminated {
            let block = self.new_block();
            self.builder.switch_to_block(block);
            self.current = Some(block);
            self.terminated = false;
        }
    }

    fn slot_for(&mut self, local: LocalId) -> Result<StackSlot, String> {
        if let Some(slot) = self.slots.get(&local) {
            return Ok(*slot);
        }
        let data = self
            .program
            .locals
            .get(local)
            .ok_or_else(|| "missing local variable".to_string())?;
        let size = self.program.types.size_of(data.ty).ok_or_else(|| {
            self.frontend.error(
                data.offset,
                format!("local {} has an incomplete type", data.name),
            )
        })?;
        let align = self.program.types.align_of(data.ty).max(1).min(16);
        let size = u32::try_from(size.max(1)).map_err(|_| "local variable is too large")?;
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            size,
            align.trailing_zeros() as u8,
        ));
        self.slots.insert(local, slot);
        Ok(slot)
    }

    fn local_addr(&mut self, local: LocalId) -> Result<Value, String> {
        if self.variables.contains_key(&local) {
            let data = self
                .program
                .locals
                .get(local)
                .ok_or_else(|| "missing local variable".to_string())?;
            return Err(self.frontend.error(
                data.offset,
                format!(
                    "internal error: promoted local {} had its address requested",
                    data.name
                ),
            ));
        }
        let storage = self
            .program
            .locals
            .get(local)
            .ok_or_else(|| "missing local".to_string())?
            .storage
            .clone();
        match storage {
            LocalStorage::Global(global) => self.global_addr(global),
            LocalStorage::Stack => {
                let slot = self.slot_for(local)?;
                let ptr = self.ptr_ty();
                Ok(self.builder.ins().stack_addr(ptr, slot, 0))
            }
        }
    }

    fn define_variable(
        &mut self,
        variable: Variable,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        let expected = self.ir_type(ty)?;
        let actual = self.builder.func.dfg.value_type(value);
        if actual != expected {
            return Err(format!(
                "internal type mismatch assigning {}: value is {actual:?}, expected {expected:?}",
                self.program.types.type_name(ty)
            ));
        }
        self.builder.def_var(variable, value);
        Ok(())
    }

    fn storage_of(&mut self, expression: ExprId) -> Result<LocalLocation, String> {
        if let hir::ExprKind::Local(local) = self.expr(expression).kind
            && let Some(variable) = self.variables.get(&local).copied()
        {
            return Ok(LocalLocation::Variable(variable));
        }
        Ok(LocalLocation::Address(self.addr(expression)?))
    }

    fn load_location(&mut self, location: LocalLocation, ty: TypeId) -> Result<Value, String> {
        match location {
            LocalLocation::Address(address) => self.load_at(address, 0, ty),
            LocalLocation::Variable(variable) => Ok(self.builder.use_var(variable)),
        }
    }

    fn store_location(
        &mut self,
        location: LocalLocation,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        match location {
            LocalLocation::Address(address) => self.store_at(address, 0, ty, value),
            LocalLocation::Variable(variable) => self.define_variable(variable, ty, value),
        }
    }

    fn initialize_variable(
        &mut self,
        variable: Variable,
        ty: TypeId,
        initializer: &Initializer,
    ) -> Result<(), String> {
        match initializer.ops.as_slice() {
            [] => {
                let ir_ty = self.ir_type(ty)?;
                let zero = self.zero_value(ir_ty);
                self.define_variable(variable, ty, zero)
            }
            [
                InitOp::Store {
                    offset: 0,
                    ty: store_ty,
                    value,
                },
            ] if *store_ty == ty => {
                let value = self.eval_scalar(*value)?;
                self.define_variable(variable, ty, value)
            }
            _ => {
                let size = self
                    .program
                    .types
                    .size_of(ty)
                    .ok_or_else(|| "initializer has an incomplete type".to_string())?;
                let align = self.program.types.align_of(ty).max(1);
                let (_, address) = self.temp_slot(size, align)?;
                self.initializer(address, initializer)?;
                let value = self.load_at(address, 0, ty)?;
                self.define_variable(variable, ty, value)
            }
        }
    }

    fn global_addr(&mut self, global: GlobalId) -> Result<Value, String> {
        let data_id = *self
            .data_ids
            .get(global)
            .ok_or_else(|| "missing global symbol".to_string())?;
        let reference = self.module.declare_data_in_func(data_id, self.builder.func);
        let ptr = self.ptr_ty();
        Ok(self.builder.ins().symbol_value(ptr, reference))
    }

    fn function_addr(&mut self, function: FunctionId) -> Result<Value, String> {
        let function_id = *self
            .functions
            .get(function)
            .ok_or_else(|| "missing function symbol".to_string())?;
        let reference = self
            .module
            .declare_func_in_func(function_id, self.builder.func);
        let ptr = self.ptr_ty();
        Ok(self.builder.ins().func_addr(ptr, reference))
    }

    fn string_addr(&mut self, bytes: &[u8]) -> Result<Value, String> {
        let data_id = define_string_data(self.module, bytes)?;
        let reference = self.module.declare_data_in_func(data_id, self.builder.func);
        let ptr = self.ptr_ty();
        Ok(self.builder.ins().symbol_value(ptr, reference))
    }

    fn finish(&mut self, function: &hir::Function, result: TypeId) -> Result<(), String> {
        if self.terminated {
            return Ok(());
        }
        let plan = self.result_plan.clone();
        match plan {
            ValuePlan::Direct { parts, .. } => {
                let mut values = Vec::with_capacity(parts.len());
                for part in parts {
                    let zero = self.zero_value(part.ir_type);
                    values.push(zero);
                }
                self.builder.ins().return_(&values);
            }
            ValuePlan::Indirect { size } => {
                let pointer = self.return_pointer.ok_or_else(|| {
                    self.frontend
                        .error(function.offset, "missing aggregate return pointer")
                })?;
                self.zero_range(pointer, 0, size)?;
                self.builder.ins().return_(&[pointer]);
            }
            ValuePlan::Scalar if self.program.types.is_void(result) => {
                self.builder.ins().return_(&[]);
            }
            ValuePlan::Scalar => {
                let ty = self
                    .ir_type(result)
                    .map_err(|message| self.frontend.error(function.offset, message))?;
                let zero = self.zero_value(ty);
                self.builder.ins().return_(&[zero]);
            }
            ValuePlan::Stack { .. } => {
                return Err(self.frontend.error(
                    function.offset,
                    "aggregate results cannot be returned on the stack",
                ));
            }
        }
        self.terminated = true;
        Ok(())
    }

    /// Read the arena node once. Nodes are immutable during code generation, so cloning
    /// the small `ExprKind` lets the emitter borrow itself mutably for recursive children.
    fn expr(&self, id: ExprId) -> Expr {
        self.program.expr(id).clone()
    }

    fn ty(&self, expression: ExprId) -> TypeId {
        self.program.expr(expression).ty
    }

    // -----------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------

    fn statement(&mut self, id: StmtId) -> Result<(), String> {
        let statement = self.program.stmt(id).clone();
        if self.terminated && !matches!(statement.kind, StmtKind::Label(_)) {
            self.ensure_open();
        }
        match statement.kind {
            StmtKind::Block(statements) => {
                for statement in statements {
                    self.statement(statement)?;
                }
                Ok(())
            }
            StmtKind::Decl(declarations) => {
                for (local, initializer) in declarations {
                    if self.program.locals[local].storage != LocalStorage::Stack {
                        continue;
                    }
                    if let Some(variable) = self.variables.get(&local).copied() {
                        if let Some(initializer) = initializer {
                            let ty = self.program.locals[local].ty;
                            self.initialize_variable(variable, ty, &initializer)?;
                        }
                        continue;
                    }
                    if let Some(initializer) = initializer {
                        let slot = self.slot_for(local)?;
                        let ptr = self.ptr_ty();
                        let address = self.builder.ins().stack_addr(ptr, slot, 0);
                        self.initializer(address, &initializer)?;
                    }
                }
                Ok(())
            }
            StmtKind::Expr(expression) => {
                self.eval(expression)?;
                Ok(())
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                self.statement(then_branch)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                if let Some(else_branch) = else_branch {
                    self.statement(else_branch)?;
                }
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(())
            }
            StmtKind::While { condition, body } => {
                let condition_block = self.new_block();
                let body_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, body_block, &[], end_block, &[]);
                self.terminated = true;
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.continue_targets.push(condition_block);
                self.statement(body)?;
                self.break_targets.pop();
                self.continue_targets.pop();
                self.jump_to(condition_block);
                self.switch_to(end_block);
                Ok(())
            }
            StmtKind::DoWhile { body, condition } => {
                let body_block = self.new_block();
                let condition_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(body_block);
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.continue_targets.push(condition_block);
                self.statement(body)?;
                self.break_targets.pop();
                self.continue_targets.pop();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, body_block, &[], end_block, &[]);
                self.terminated = true;
                self.switch_to(end_block);
                Ok(())
            }
            StmtKind::For {
                init,
                condition,
                step,
                body,
            } => {
                if let Some(init) = init {
                    self.statement(init)?;
                }
                let condition_block = self.new_block();
                let body_block = self.new_block();
                let step_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                if let Some(condition) = condition {
                    let condition = self.condition(condition)?;
                    self.builder
                        .ins()
                        .brif(condition, body_block, &[], end_block, &[]);
                } else {
                    self.builder.ins().jump(body_block, &[]);
                }
                self.terminated = true;
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.continue_targets.push(step_block);
                self.statement(body)?;
                self.break_targets.pop();
                self.continue_targets.pop();
                self.jump_to(step_block);
                self.switch_to(step_block);
                if let Some(step) = step {
                    self.eval(step)?;
                }
                self.jump_to(condition_block);
                self.switch_to(end_block);
                Ok(())
            }
            StmtKind::Switch {
                value,
                cases,
                default,
                body,
            } => {
                let end_block = self.new_block();
                let value_type = self.ty(value);
                let value = self.eval_scalar(value)?;
                let value = self.convert_integer_to_i64(value, value_type, 0)?;
                self.switch_statement(value, &cases, default.as_deref(), body, end_block)
            }
            StmtKind::Label(name) => {
                let block = *self
                    .labels
                    .get(&name)
                    .ok_or_else(|| format!("missing label block {name}"))?;
                self.switch_to(block);
                Ok(())
            }
            StmtKind::Goto(name) => {
                let block = *self
                    .labels
                    .get(&name)
                    .ok_or_else(|| format!("undefined label {name}"))?;
                self.jump_to(block);
                Ok(())
            }
            StmtKind::ComputedGoto(expression) => {
                let table_dispatch = label_table_dispatch(self.program, expression).and_then(
                    |(global, index_expression)| {
                        if !self.program.types.is_integer(self.ty(index_expression)) {
                            return None;
                        }
                        self.table_dispatches.get(&global).map(|dispatch| {
                            (
                                index_expression,
                                dispatch.block,
                                dispatch.index,
                                dispatch.targets.len(),
                            )
                        })
                    },
                );
                if let Some((index_expression, block, variable, length)) = table_dispatch {
                    let index_ty = self.ty(index_expression);
                    let index = self.eval_scalar(index_expression)?;
                    let index = self.table_dispatch_index(index, index_ty, length)?;
                    self.builder.def_var(variable, index);
                    self.jump_to(block);
                    return Ok(());
                }
                let expression_ty = self.ty(expression);
                let target = self.eval_scalar(expression)?;
                let target = self.convert_integer_to_i64(target, expression_ty, 0)?;
                let base = self
                    .builder
                    .ins()
                    .iconst(types::I64, self.label_base as i64);
                let target = self.builder.ins().isub(target, base);
                let index = self.builder.ins().ireduce(types::I32, target);
                let dispatch = self.computed_goto.ok_or_else(|| {
                    "internal error: computed goto without a dispatcher".to_string()
                })?;
                self.generic_computed_goto_used = true;
                self.builder.def_var(dispatch.index, index);
                self.jump_to(dispatch.block);
                Ok(())
            }
            StmtKind::Break => {
                let target = *self
                    .break_targets
                    .last()
                    .ok_or_else(|| "break outside a breakable statement".to_string())?;
                self.jump_to(target);
                Ok(())
            }
            StmtKind::Continue => {
                let target = *self
                    .continue_targets
                    .last()
                    .ok_or_else(|| "continue outside a loop".to_string())?;
                self.jump_to(target);
                Ok(())
            }
            StmtKind::Return(value) => {
                match value {
                    Some(value) if self.program.types.is_record(self.result) => {
                        let source = self.addr(value)?;
                        match self.result_plan.clone() {
                            ValuePlan::Direct { parts, .. } => {
                                let mut values = Vec::with_capacity(parts.len());
                                for part in &parts {
                                    values.push(self.load_aggregate_part(source, part)?);
                                }
                                self.terminated = true;
                                self.builder.ins().return_(&values);
                            }
                            ValuePlan::Indirect { size } => {
                                let destination = self.return_pointer.ok_or_else(|| {
                                    "missing aggregate return pointer".to_string()
                                })?;
                                self.copy_bytes(destination, 0, source, 0, size)?;
                                self.terminated = true;
                                self.builder.ins().return_(&[destination]);
                            }
                            ValuePlan::Scalar => {
                                return Err("missing aggregate return ABI".into());
                            }
                            ValuePlan::Stack { .. } => {
                                return Err(
                                    "aggregate results cannot be returned on the stack".into()
                                );
                            }
                        }
                    }
                    Some(value) => {
                        let value = self.eval_scalar(value)?;
                        self.terminated = true;
                        self.builder.ins().return_(&[value]);
                    }
                    None => {
                        self.terminated = true;
                        self.builder.ins().return_(&[]);
                    }
                }
                Ok(())
            }
            StmtKind::Empty => Ok(()),
        }
    }

    fn switch_statement(
        &mut self,
        value: Value,
        cases: &[(i64, String)],
        default: Option<&str>,
        body: StmtId,
        end_block: Block,
    ) -> Result<(), String> {
        let default_block = if let Some(default) = default {
            *self
                .labels
                .get(default)
                .ok_or_else(|| format!("missing default label block {default}"))?
        } else {
            end_block
        };
        let mut branches = Vec::with_capacity(cases.len());
        for (case_value, label) in cases {
            let target = *self
                .labels
                .get(label)
                .ok_or_else(|| format!("missing case label block {label}"))?;
            branches.push((*case_value, target));
        }
        if !self.switch_jump_table(value, &branches, default_block) {
            for (case_value, target) in &branches {
                let next = self.new_block();
                let condition = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::Equal, value, *case_value);
                self.builder.ins().brif(condition, *target, &[], next, &[]);
                self.terminated = true;
                self.switch_to(next);
            }
            self.jump_to(default_block);
        }
        let body_block = self.new_block();
        self.switch_to(body_block);
        self.break_targets.push(end_block);
        self.statement(body)?;
        self.break_targets.pop();
        self.jump_to(end_block);
        self.switch_to(end_block);
        Ok(())
    }

    fn finish_computed_goto(&mut self) -> Result<(), String> {
        let Some(dispatch) = self.computed_goto else {
            return Ok(());
        };
        let trap = dispatch.trap;
        let mut table_dispatches = self
            .table_dispatches
            .iter()
            .map(|(global, dispatch)| {
                (
                    *global,
                    dispatch.block,
                    dispatch.index,
                    dispatch.targets.clone(),
                )
            })
            .collect::<Vec<_>>();
        table_dispatches.sort_by_key(|(global, ..)| *global);
        for (_, block, index_variable, targets) in table_dispatches {
            self.switch_to(block);
            if targets.is_empty() {
                self.jump_to(trap);
            } else {
                let target_calls = targets
                    .iter()
                    .map(|target| self.builder.func.dfg.block_call(*target, &[]))
                    .collect::<Vec<_>>();
                let default = self.builder.func.dfg.block_call(trap, &[]);
                let table = self
                    .builder
                    .create_jump_table(JumpTableData::new(default, &target_calls));
                let index = self.builder.use_var(index_variable);
                self.builder.ins().br_table(index, table);
                self.terminated = true;
            }
        }
        if self.generic_computed_goto_used {
            self.switch_to(dispatch.block);
            let targets = self.label_targets.clone();
            if targets.is_empty() {
                self.jump_to(trap);
            } else {
                let targets = targets
                    .iter()
                    .map(|block| self.builder.func.dfg.block_call(*block, &[]))
                    .collect::<Vec<_>>();
                let default = self.builder.func.dfg.block_call(trap, &[]);
                let table = self
                    .builder
                    .create_jump_table(JumpTableData::new(default, &targets));
                let index = self.builder.use_var(dispatch.index);
                self.builder.ins().br_table(index, table);
                self.terminated = true;
            }
        }
        self.switch_to(trap);
        self.builder.ins().trap(TrapCode::unwrap_user(1));
        self.terminated = true;
        Ok(())
    }

    fn table_dispatch_index(
        &mut self,
        value: Value,
        from: TypeId,
        length: usize,
    ) -> Result<Value, String> {
        let width = self
            .program
            .types
            .integer_width(from)
            .ok_or_else(|| "computed goto table index is not an integer".to_string())?;
        if width > 32 {
            let index = self.extend_to_i64(value, from, 0)?;
            let in_range =
                self.builder
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedLessThan, index, length as i64);
            let valid = self.new_block();
            let trap = self
                .computed_goto
                .ok_or_else(|| "missing computed goto trap block".to_string())?
                .trap;
            self.builder.ins().brif(in_range, valid, &[], trap, &[]);
            self.terminated = true;
            self.switch_to(valid);
            Ok(self.builder.ins().ireduce(types::I32, index))
        } else if width == 32 {
            Ok(value)
        } else if self.program.types.is_unsigned(from) {
            Ok(self.builder.ins().uextend(types::I32, value))
        } else {
            Ok(self.builder.ins().sextend(types::I32, value))
        }
    }

    fn switch_jump_table(
        &mut self,
        value: Value,
        branches: &[(i64, Block)],
        default: Block,
    ) -> bool {
        // A comparison chain is smaller for short or sparse switches.  Use a
        // dense jump table when the range is no more than twice the number of
        // cases, while bounding the table size for pathological inputs.
        const MIN_CASES: usize = 4;
        const MAX_SPAN: i128 = 1024;
        if branches.len() < MIN_CASES {
            return false;
        }
        let Some((minimum, _)) = branches
            .iter()
            .min_by_key(|(case_value, _)| *case_value)
            .copied()
        else {
            return false;
        };
        let Some((maximum, _)) = branches
            .iter()
            .max_by_key(|(case_value, _)| *case_value)
            .copied()
        else {
            return false;
        };
        let span = i128::from(maximum) - i128::from(minimum) + 1;
        if span <= 0 || span > MAX_SPAN || span > branches.len() as i128 * 2 {
            return false;
        }

        // Every jump-table edge needs its own BlockCall value list.  BlockCall
        // handles share their argument list, and the SSA builder later appends
        // block arguments to each edge independently.
        let mut targets = Vec::with_capacity(span as usize);
        for _ in 0..span {
            targets.push(self.builder.func.dfg.block_call(default, &[]));
        }
        for (case_value, block) in branches {
            let offset = (i128::from(*case_value) - i128::from(minimum)) as usize;
            targets[offset] = self.builder.func.dfg.block_call(*block, &[]);
        }
        let default_call = self.builder.func.dfg.block_call(default, &[]);
        let table = self
            .builder
            .create_jump_table(JumpTableData::new(default_call, &targets));
        let index = if minimum == 0 {
            value
        } else {
            let minimum = self.builder.ins().iconst(types::I64, minimum);
            self.builder.ins().isub(value, minimum)
        };
        // `br_table` only accepts an I32 index.  Check the full 64-bit range
        // before narrowing so a value with high bits set cannot wrap into a
        // valid table entry.
        let in_range = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThan, index, span as i64);
        let in_range_block = self.new_block();
        self.builder
            .ins()
            .brif(in_range, in_range_block, &[], default, &[]);
        self.terminated = true;
        self.switch_to(in_range_block);
        let index = self.builder.ins().ireduce(types::I32, index);
        self.builder.ins().br_table(index, table);
        self.terminated = true;
        true
    }

    // -----------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------

    fn condition(&mut self, expression: ExprId) -> Result<Value, String> {
        let ty = self.ty(expression);
        let value = self.eval_scalar(expression)?;
        self.truthy(value, ty)
    }

    fn truthy(&mut self, value: Value, ty: TypeId) -> Result<Value, String> {
        Ok(match self.program.types.kind(ty) {
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => {
                let zero = if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(0.0)
                } else {
                    self.builder.ins().f64const(0.0)
                };
                self.builder.ins().fcmp(FloatCC::NotEqual, value, zero)
            }
            TypeKind::Void
            | TypeKind::Array(_, _)
            | TypeKind::Function(_)
            | TypeKind::Struct(_)
            | TypeKind::Union(_) => {
                return Err(format!(
                    "cannot test value of type {}",
                    self.program.types.type_name(ty)
                ));
            }
            _ => self.builder.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
        })
    }

    fn eval(&mut self, expression: ExprId) -> Result<Option<Value>, String> {
        let node = self.expr(expression);
        match &node.kind {
            hir::ExprKind::Assign {
                op: None,
                target,
                value,
                ..
            } if self.program.types.is_record(self.ty(*target)) => {
                let destination = self.addr(*target)?;
                let source = self.addr(*value)?;
                let size = self
                    .program
                    .types
                    .size_of(self.ty(*target))
                    .ok_or_else(|| "aggregate assignment has incomplete type".to_string())?;
                self.copy_bytes(destination, 0, source, 0, size)?;
                Ok(None)
            }
            hir::ExprKind::Comma(expressions) => {
                let mut last = None;
                for expression in expressions {
                    last = self.eval(*expression)?;
                }
                Ok(last)
            }
            _ if self.program.types.is_void(node.ty) => {
                self.eval_void(expression)?;
                Ok(None)
            }
            _ if self.program.types.is_aggregate(node.ty) => {
                if matches!(
                    node.kind,
                    hir::ExprKind::Call { .. }
                        | hir::ExprKind::Conditional { .. }
                        | hir::ExprKind::Comma(_)
                        | hir::ExprKind::VaArg { .. }
                ) {
                    let _ = self.addr(expression)?;
                }
                Ok(None)
            }
            _ => Ok(Some(self.eval_scalar(expression)?)),
        }
    }

    fn eval_void(&mut self, expression: ExprId) -> Result<(), String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Cast(inner) => {
                if !self.program.types.is_void(self.ty(inner)) {
                    let _ = self.eval_scalar(inner)?;
                } else {
                    self.eval_void(inner)?;
                }
                Ok(())
            }
            hir::ExprKind::Call { callee, arguments } => {
                let _ = self.emit_call(callee, &arguments)?;
                Ok(())
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                self.eval_void(then_expr)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                self.eval_void(else_expr)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(())
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in expressions {
                    self.eval(expression)?;
                }
                Ok(())
            }
            hir::ExprKind::VaStart { list } => self.va_start(list),
            hir::ExprKind::VaEnd { list } => {
                let _ = self.eval_scalar(list)?;
                Ok(())
            }
            hir::ExprKind::VaCopy {
                destination,
                source,
            } => self.va_copy(destination, source),
            _ => {
                let _ = self.eval(expression)?;
                Ok(())
            }
        }
    }

    fn va_list_object_type(&self, list: ExprId) -> Result<TypeId, String> {
        let address_ty = self.ty(list);
        let object = self.program.types.pointee(address_ty).ok_or_else(|| {
            self.frontend
                .error(self.expr(list).offset, "va_list argument is not an address")
        })?;
        if !self.program.types.is_pointer(object) {
            return Err(self.frontend.error(
                self.expr(list).offset,
                "va_list must have pointer representation",
            ));
        }
        Ok(object)
    }

    fn va_start(&mut self, list: ExprId) -> Result<(), String> {
        let _list_ty = self.va_list_object_type(list)?;
        let address = self.eval_scalar(list)?;
        let save_area = self.variadic_save_area;
        let variadic = self.variadic.clone().ok_or_else(|| {
            self.frontend.error(
                self.expr(list).offset,
                "va_start outside a variadic function",
            )
        })?;
        let pointer_ty = self.ptr_ty();
        self.abi.initialize_va_list(
            &mut self.builder,
            &self.program.types,
            &variadic,
            pointer_ty,
            address,
            save_area,
        )
    }

    fn va_copy(&mut self, destination: ExprId, source: ExprId) -> Result<(), String> {
        let destination_ty = self.va_list_object_type(destination)?;
        let source_ty = self.va_list_object_type(source)?;
        if destination_ty != source_ty {
            return Err(self.frontend.error(
                self.expr(destination).offset,
                "va_copy va_list type mismatch",
            ));
        }
        let destination = self.eval_scalar(destination)?;
        let source = self.eval_scalar(source)?;
        let pointer_ty = self.ptr_ty();
        self.abi.copy_va_list(
            &mut self.builder,
            &self.program.types,
            pointer_ty,
            destination,
            source,
        )
    }

    fn va_arg_address(&mut self, list: ExprId, result_ty: TypeId) -> Result<Value, String> {
        let list_ty = self.va_list_object_type(list)?;
        let plan = self.abi.va_arg_plan(&self.program.types, result_ty)?;
        let list_address = self.eval_scalar(list)?;
        let current = self.load_at(list_address, 0, list_ty)?;
        match plan {
            VaArgPlan::Slot {
                slot_size,
                indirect,
            } => {
                let slot_size = i64::try_from(slot_size)
                    .map_err(|_| "va_arg slot size is too large".to_string())?;
                let next = self.builder.ins().iadd_imm_s(current, slot_size);
                self.store_at(list_address, 0, list_ty, next)?;
                if indirect {
                    let pointer_ty = self.ptr_ty();
                    Ok(self
                        .builder
                        .ins()
                        .load(pointer_ty, self.mem_flags, current, 0))
                } else {
                    Ok(current)
                }
            }
            VaArgPlan::SystemV {
                size,
                align,
                parts,
                memory,
            } => self.va_arg_systemv_address(current, size, align, &parts, memory),
        }
    }

    fn va_arg_systemv_address(
        &mut self,
        tag: Value,
        size: usize,
        align: usize,
        parts: &[VaArgPart],
        memory: bool,
    ) -> Result<Value, String> {
        let pointer_ty = self.ptr_ty();
        let alignment = align.max(8);
        let (_, result) = self.temp_slot(size.max(1), alignment)?;
        self.zero_range(result, 0, size)?;

        let gp_offset = self.builder.ins().load(types::I32, self.mem_flags, tag, 0);
        let fp_offset = self.builder.ins().load(types::I32, self.mem_flags, tag, 4);
        let overflow = self.builder.ins().load(pointer_ty, self.mem_flags, tag, 8);
        let save_area = self.builder.ins().load(pointer_ty, self.mem_flags, tag, 16);

        if memory {
            self.va_arg_overflow_copy(tag, overflow, result, size, alignment, pointer_ty)?;
            return Ok(result);
        }

        let gpr_needed = parts
            .iter()
            .filter(|part| part.class == VaClass::Integer)
            .count();
        let fp_needed = parts
            .iter()
            .filter(|part| part.class == VaClass::Sse)
            .count();
        let mut conditions = Vec::new();
        if gpr_needed > 6 {
            conditions.push(self.builder.ins().iconst(types::I8, 0));
        } else if gpr_needed > 0 {
            let limit = self
                .builder
                .ins()
                .iconst(types::I32, ((6 - gpr_needed) * 8) as i64);
            conditions.push(self.builder.ins().icmp(
                IntCC::UnsignedLessThanOrEqual,
                gp_offset,
                limit,
            ));
        }
        if fp_needed > 8 {
            conditions.push(self.builder.ins().iconst(types::I8, 0));
        } else if fp_needed > 0 {
            let limit = self
                .builder
                .ins()
                .iconst(types::I32, (48 + (8 - fp_needed) * 16) as i64);
            conditions.push(self.builder.ins().icmp(
                IntCC::UnsignedLessThanOrEqual,
                fp_offset,
                limit,
            ));
        }
        let available = conditions
            .into_iter()
            .reduce(|left, right| self.builder.ins().band(left, right))
            .unwrap_or_else(|| self.builder.ins().iconst(types::I8, 1));

        let register_block = self.new_block();
        let overflow_block = self.new_block();
        let merge_block = self.new_block();
        self.builder
            .ins()
            .brif(available, register_block, &[], overflow_block, &[]);
        self.terminated = true;

        self.switch_to(register_block);
        let mut gp_cursor = gp_offset;
        let mut fp_cursor = fp_offset;
        for part in parts {
            let class = part.class;
            let part_type = match class {
                VaClass::Integer => types::I64,
                VaClass::Sse => types::F64,
            };
            let offset = match class {
                VaClass::Integer => gp_cursor,
                VaClass::Sse => fp_cursor,
            };
            let offset = self.builder.ins().uextend(types::I64, offset);
            let slot = self.builder.ins().iadd(save_area, offset);
            let value = self.builder.ins().load(part_type, self.mem_flags, slot, 0);
            let physical = ValuePart {
                offset: part.offset,
                size: part.size,
                ir_type: part_type,
            };
            self.store_aggregate_part(result, &physical, value)?;
            match class {
                VaClass::Integer => {
                    gp_cursor = self.builder.ins().iadd_imm_s(gp_cursor, 8);
                }
                VaClass::Sse => {
                    fp_cursor = self.builder.ins().iadd_imm_s(fp_cursor, 16);
                }
            }
        }
        self.builder.ins().store(self.mem_flags, gp_cursor, tag, 0);
        self.builder.ins().store(self.mem_flags, fp_cursor, tag, 4);
        self.jump_to(merge_block);

        self.switch_to(overflow_block);
        self.va_arg_overflow_copy(tag, overflow, result, size, alignment, pointer_ty)?;
        self.jump_to(merge_block);
        self.switch_to(merge_block);
        Ok(result)
    }

    fn va_arg_overflow_copy(
        &mut self,
        tag: Value,
        overflow: Value,
        result: Value,
        size: usize,
        alignment: usize,
        pointer_ty: ir::Type,
    ) -> Result<(), String> {
        let overflow = if alignment > 1 {
            let mask = alignment - 1;
            let mask_value = self.builder.ins().iconst(pointer_ty, mask as i64);
            let sum = self.builder.ins().iadd(overflow, mask_value);
            let inverse = self.builder.ins().iconst(pointer_ty, !(mask as i64));
            self.builder.ins().band(sum, inverse)
        } else {
            overflow
        };
        self.copy_bytes(result, 0, overflow, 0, size)?;
        let advance = size.div_ceil(8).saturating_mul(8) as i64;
        let next = self.builder.ins().iadd_imm_s(overflow, advance);
        self.builder.ins().store(self.mem_flags, next, tag, 8);
        Ok(())
    }

    fn eval_scalar(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        let at = node.offset;
        let ty = node.ty;
        Ok(match node.kind {
            hir::ExprKind::Int(value) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, value as i64)
            }
            hir::ExprKind::LabelAddress(id) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, id as i64)
            }
            hir::ExprKind::Float(value) => {
                if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(value as f32)
                } else {
                    self.builder.ins().f64const(value)
                }
            }
            hir::ExprKind::Local(local) => {
                if let Some(variable) = self.variables.get(&local).copied() {
                    self.builder.use_var(variable)
                } else {
                    let address = self.local_addr(local)?;
                    self.load_at(address, 0, ty)?
                }
            }
            hir::ExprKind::Global(_)
            | hir::ExprKind::String(_)
            | hir::ExprKind::Deref(_)
            | hir::ExprKind::Member { .. }
            | hir::ExprKind::Index { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::Function(_) => {
                return Err(self.frontend.error(at, "function used without decay"));
            }
            hir::ExprKind::Decay(inner) | hir::ExprKind::AddressOf(inner) => self.addr(inner)?,
            hir::ExprKind::Cast(inner) => {
                let inner_ty = self.ty(inner);
                let value = self.eval_scalar(inner)?;
                self.convert_scalar(value, inner_ty, ty, at)?
            }
            hir::ExprKind::Unary { op, operand } => {
                let operand_ty = self.ty(operand);
                let value = self.eval_scalar(operand)?;
                match op {
                    UnaryOp::Plus => value,
                    UnaryOp::Negate => {
                        if self.program.types.is_float(ty) {
                            self.builder.ins().fneg(value)
                        } else {
                            self.builder.ins().ineg(value)
                        }
                    }
                    UnaryOp::BitNot => self.builder.ins().bnot(value),
                    UnaryOp::LogicalNot => {
                        let truth = self.truthy(value, operand_ty)?;
                        let zero = self.builder.ins().iconst(types::I8, 0);
                        let inverted = self.builder.ins().icmp(IntCC::Equal, truth, zero);
                        self.builder.ins().uextend(types::I32, inverted)
                    }
                }
            }
            hir::ExprKind::Binary { op, left, right } => {
                self.binary_expression(op, left, right, ty, at)?
            }
            hir::ExprKind::Assign {
                op,
                op_ty,
                target,
                value,
            } => self.assign_expression(op, op_ty, target, value, at)?,
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let ir_ty = self.ir_type(ty)?;
                let size =
                    self.program.types.size_of(ty).ok_or_else(|| {
                        self.frontend.error(at, "conditional has incomplete type")
                    })?;
                let align = self.program.types.align_of(ty).max(1).min(16);
                let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    u32::try_from(size).map_err(|_| "conditional result is too large")?,
                    align.trailing_zeros() as u8,
                ));
                let pointer = self.ptr_ty();
                let address = self.builder.ins().stack_addr(pointer, slot, 0);
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                let value = self.eval_scalar(then_expr)?;
                self.builder.ins().store(self.mem_flags, value, address, 0);
                self.jump_to(merge_block);
                self.switch_to(else_block);
                let value = self.eval_scalar(else_expr)?;
                self.builder.ins().store(self.mem_flags, value, address, 0);
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                self.builder.ins().load(ir_ty, self.mem_flags, address, 0)
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(at, "empty comma expression"))?;
                self.eval_scalar(*last)?
            }
            hir::ExprKind::IncDec {
                target,
                delta,
                prefix,
            } => self.inc_dec(target, delta, prefix, at)?,
            hir::ExprKind::Call { callee, arguments } => self
                .emit_call(callee, &arguments)?
                .ok_or_else(|| self.frontend.error(at, "void function used as a value"))?,
            hir::ExprKind::VaArg { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::VaStart { .. }
            | hir::ExprKind::VaEnd { .. }
            | hir::ExprKind::VaCopy { .. } => {
                return Err(self.frontend.error(at, "va_list operation used as a value"));
            }
        })
    }

    fn addr(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Local(local) => self.local_addr(local),
            hir::ExprKind::Global(global) => self.global_addr(global),
            hir::ExprKind::Function(function) => self.function_addr(function),
            hir::ExprKind::String(bytes) => self.string_addr(&bytes),
            hir::ExprKind::Deref(inner) => self.eval_scalar(inner),
            hir::ExprKind::VaArg { list } => self.va_arg_address(list, node.ty),
            hir::ExprKind::Decay(inner)
                if matches!(
                    self.program.types.kind(self.ty(inner)),
                    TypeKind::Array(_, _) | TypeKind::Function(_)
                ) =>
            {
                self.addr(inner)
            }
            hir::ExprKind::Member { base, offset } => {
                let base = self.addr(base)?;
                if offset == 0 {
                    Ok(base)
                } else {
                    let offset = i64::try_from(offset).map_err(|_| "member offset is too large")?;
                    Ok(self.builder.ins().iadd_imm_s(base, offset))
                }
            }
            hir::ExprKind::Index { base, index } => {
                let pointer = self.eval_scalar(base)?;
                let pointer_ty = self.ty(base);
                let element_size = self
                    .program
                    .types
                    .pointee(pointer_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| {
                        self.frontend
                            .error(node.offset, "subscripted type has no size")
                    })?;
                let index_ty = self.ty(index);
                let index = self.eval_scalar(index)?;
                let index = self.extend_to_i64(index, index_ty, node.offset)?;
                let offset = if element_size == 1 {
                    index
                } else {
                    let stride = self.builder.ins().iconst(types::I64, element_size as i64);
                    self.builder.ins().imul(index, stride)
                };
                Ok(self.builder.ins().iadd(pointer, offset))
            }
            hir::ExprKind::Call { callee, arguments } if self.program.types.is_record(node.ty) => {
                self.emit_call(callee, &arguments)?.ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "aggregate call returned no value")
                })
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } if self.program.types.is_record(node.ty) => {
                let size = self.program.types.size_of(node.ty).ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "incomplete conditional result")
                })?;
                let align = self.program.types.align_of(node.ty).max(1);
                let (_, result) = self.temp_slot(size, align)?;
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                let source = self.addr(then_expr)?;
                self.copy_bytes(result, 0, source, 0, size)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                let source = self.addr(else_expr)?;
                self.copy_bytes(result, 0, source, 0, size)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(result)
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(node.offset, "empty comma expression"))?;
                self.addr(*last)
            }
            _ => Err(self
                .frontend
                .error(node.offset, "expression is not addressable")),
        }
    }

    fn load_at(&mut self, address: Value, offset: usize, ty: TypeId) -> Result<Value, String> {
        let ir_ty = self.ir_type(ty)?;
        let offset = i32::try_from(offset).map_err(|_| "load offset is too large".to_string())?;
        Ok(self
            .builder
            .ins()
            .load(ir_ty, self.mem_flags, address, offset))
    }

    fn zero_value(&mut self, ty: ir::Type) -> Value {
        match ty {
            types::F32 => self.builder.ins().f32const(0.0),
            types::F64 => self.builder.ins().f64const(0.0),
            _ => self.builder.ins().iconst(ty, 0),
        }
    }

    fn load_aggregate_part(&mut self, address: Value, part: &ValuePart) -> Result<Value, String> {
        let offset =
            i32::try_from(part.offset).map_err(|_| "aggregate offset is too large".to_string())?;
        let full = part.ir_type.bytes() as usize;
        if part.size > full {
            return Err("aggregate part is larger than its physical type".into());
        }
        if part.size == full {
            return Ok(self
                .builder
                .ins()
                .load(part.ir_type, self.mem_flags, address, offset));
        }
        let (_, temporary) = self.temp_slot(full, 8)?;
        self.zero_range(temporary, 0, full)?;
        self.copy_bytes(temporary, 0, address, part.offset, part.size)?;
        Ok(self
            .builder
            .ins()
            .load(part.ir_type, self.mem_flags, temporary, 0))
    }

    fn store_aggregate_part(
        &mut self,
        address: Value,
        part: &ValuePart,
        value: Value,
    ) -> Result<(), String> {
        let actual = self.builder.func.dfg.value_type(value);
        if actual != part.ir_type {
            return Err(format!(
                "aggregate type mismatch: value is {actual:?}, expected {:?}",
                part.ir_type
            ));
        }
        let offset =
            i32::try_from(part.offset).map_err(|_| "aggregate offset is too large".to_string())?;
        let full = part.ir_type.bytes() as usize;
        if part.size > full {
            return Err("aggregate part is larger than its physical type".into());
        }
        if part.size == full {
            self.builder
                .ins()
                .store(self.mem_flags, value, address, offset);
            return Ok(());
        }
        let (_, temporary) = self.temp_slot(full, 8)?;
        self.builder
            .ins()
            .store(self.mem_flags, value, temporary, 0);
        self.copy_bytes(address, part.offset, temporary, 0, part.size)
    }

    fn extend_aggregate_bits(&mut self, bits: Value) -> Result<Value, String> {
        match self.builder.func.dfg.value_type(bits) {
            types::I8 | types::I16 | types::I32 => Ok(self.builder.ins().uextend(types::I64, bits)),
            types::I64 => Ok(bits),
            other => Err(format!("invalid direct aggregate slot type {other:?}")),
        }
    }

    fn store_at(
        &mut self,
        address: Value,
        offset: usize,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        let ir_ty = self.ir_type(ty)?;
        let actual = self.builder.func.dfg.value_type(value);
        if actual != ir_ty {
            return Err(format!(
                "internal type mismatch storing {}: value is {actual:?}, expected {ir_ty:?}",
                self.program.types.type_name(ty)
            ));
        }
        let offset = i32::try_from(offset).map_err(|_| "store offset is too large".to_string())?;
        self.builder
            .ins()
            .store(self.mem_flags, value, address, offset);
        Ok(())
    }

    fn temp_slot(&mut self, size: usize, align: usize) -> Result<(StackSlot, Value), String> {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            u32::try_from(size.max(1)).map_err(|_| "temporary is too large")?,
            align.max(1).min(16).trailing_zeros() as u8,
        ));
        let pointer = self.ptr_ty();
        let address = self.builder.ins().stack_addr(pointer, slot, 0);
        Ok((slot, address))
    }

    // -----------------------------------------------------------------
    // Initializers and memory
    // -----------------------------------------------------------------

    fn initializer(&mut self, base: Value, initializer: &Initializer) -> Result<(), String> {
        self.zero_range(base, 0, initializer.size)?;
        for op in &initializer.ops {
            match op {
                InitOp::Store { offset, ty, value } => {
                    let value = self.eval_scalar(*value)?;
                    self.store_at(base, *offset, *ty, value)?;
                }
                InitOp::Copy { offset, ty, value } => {
                    let source = self.addr(*value)?;
                    let size = self
                        .program
                        .types
                        .size_of(*ty)
                        .ok_or_else(|| "initializer copy has incomplete type".to_string())?;
                    self.copy_bytes(base, *offset, source, 0, size)?;
                }
                InitOp::Bytes { offset, bytes } => {
                    self.write_bytes(base, *offset, bytes)?;
                }
            }
        }
        Ok(())
    }

    fn zero_range(&mut self, base: Value, offset: usize, size: usize) -> Result<(), String> {
        let mut cursor = offset;
        let end = offset.checked_add(size).ok_or("initializer is too large")?;
        while cursor + 8 <= end {
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder.ins().store(
                self.mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 8;
        }
        if cursor + 4 <= end {
            let zero = self.builder.ins().iconst(types::I32, 0);
            self.builder.ins().store(
                self.mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 4;
        }
        if cursor + 2 <= end {
            let zero = self.builder.ins().iconst(types::I16, 0);
            self.builder.ins().store(
                self.mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 2;
        }
        if cursor < end {
            let zero = self.builder.ins().iconst(types::I8, 0);
            self.builder.ins().store(
                self.mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
        }
        Ok(())
    }

    fn write_bytes(&mut self, base: Value, offset: usize, bytes: &[u8]) -> Result<(), String> {
        for (index, byte) in bytes.iter().enumerate() {
            let value = self.builder.ins().iconst(types::I8, i64::from(*byte));
            let at =
                i32::try_from(offset + index).map_err(|_| "initializer offset is too large")?;
            self.builder.ins().store(self.mem_flags, value, base, at);
        }
        Ok(())
    }

    fn copy_bytes(
        &mut self,
        destination: Value,
        destination_offset: usize,
        source: Value,
        source_offset: usize,
        size: usize,
    ) -> Result<(), String> {
        let mut offset = 0usize;
        while offset + 8 <= size {
            let value = self.builder.ins().load(
                types::I64,
                self.mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                self.mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 8;
        }
        if offset + 4 <= size {
            let value = self.builder.ins().load(
                types::I32,
                self.mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                self.mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 4;
        }
        if offset + 2 <= size {
            let value = self.builder.ins().load(
                types::I16,
                self.mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                self.mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 2;
        }
        if offset < size {
            let value = self.builder.ins().load(
                types::I8,
                self.mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                self.mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Scalar conversions and arithmetic
    // -----------------------------------------------------------------

    fn convert_scalar(
        &mut self,
        value: Value,
        from: TypeId,
        to: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if from == to {
            return Ok(value);
        }
        let target_kind = self.program.types.kind(to).clone();
        match target_kind {
            TypeKind::Bool => return self.truthy(value, from),
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => {
                if self.program.types.is_float(from) {
                    let from_ir = self.ir_type(from)?;
                    let to_ir = self.ir_type(to)?;
                    if from_ir == to_ir {
                        return Ok(value);
                    }
                    return Ok(if to_ir == types::F32 {
                        self.builder.ins().fdemote(types::F32, value)
                    } else {
                        self.builder.ins().fpromote(types::F64, value)
                    });
                }
                if self.program.types.is_integer(from) {
                    let to_ir = self.ir_type(to)?;
                    let value = match self.program.types.integer_width(from) {
                        Some(64) => value,
                        Some(width) => {
                            let src_ir = self.ir_type(from)?;
                            if self.program.types.is_unsigned(from) {
                                self.builder.ins().uextend(types::I64, value)
                            } else {
                                let _ = (width, src_ir);
                                self.builder.ins().sextend(types::I64, value)
                            }
                        }
                        None => value,
                    };
                    return Ok(if self.program.types.is_unsigned(from) {
                        self.builder.ins().fcvt_from_uint(to_ir, value)
                    } else {
                        self.builder.ins().fcvt_from_sint(to_ir, value)
                    });
                }
                return Err(self.frontend.error(at, "unsupported float conversion"));
            }
            TypeKind::Pointer(_) => {
                if self.program.types.is_pointer(from) {
                    return Ok(value);
                }
                if self.program.types.is_integer(from) {
                    return Ok(self.extend_to_pointer(value, from));
                }
                return Err(self.frontend.error(at, "unsupported pointer conversion"));
            }
            _ if self.program.types.is_integer(to) => {
                let to_ir = self.ir_type(to)?;
                if self.program.types.is_float(from) {
                    return Ok(if self.program.types.is_unsigned(to) {
                        self.builder.ins().fcvt_to_uint_sat(to_ir, value)
                    } else {
                        self.builder.ins().fcvt_to_sint_sat(to_ir, value)
                    });
                }
                if !self.program.types.is_integer(from) && !self.program.types.is_pointer(from) {
                    return Err(self.frontend.error(at, "unsupported integer conversion"));
                }
                let from_ir = if self.program.types.is_pointer(from) {
                    self.ptr_ty()
                } else {
                    self.ir_type(from)?
                };
                if from_ir == to_ir {
                    return Ok(value);
                }
                let from_width = self.builder.func.dfg.value_type(value).bits();
                let to_width = to_ir.bits();
                if from_width == to_width {
                    Ok(value)
                } else if to_width < from_width {
                    Ok(self.builder.ins().ireduce(to_ir, value))
                } else if self.program.types.is_unsigned(from)
                    || self.program.types.is_pointer(from)
                {
                    Ok(self.builder.ins().uextend(to_ir, value))
                } else {
                    Ok(self.builder.ins().sextend(to_ir, value))
                }
            }
            _ => Err(self.frontend.error(
                at,
                format!(
                    "unsupported conversion from {} to {}",
                    self.program.types.type_name(from),
                    self.program.types.type_name(to)
                ),
            )),
        }
    }

    fn extend_to_pointer(&mut self, value: Value, from: TypeId) -> Value {
        let ptr_ty = self.ptr_ty();
        let actual = self.builder.func.dfg.value_type(value);
        if actual == ptr_ty {
            return value;
        }
        if actual.bits() < ptr_ty.bits() {
            if self.program.types.is_unsigned(from) {
                self.builder.ins().uextend(ptr_ty, value)
            } else {
                self.builder.ins().sextend(ptr_ty, value)
            }
        } else {
            self.builder.ins().ireduce(ptr_ty, value)
        }
    }

    fn extend_to_i64(&mut self, value: Value, from: TypeId, _at: usize) -> Result<Value, String> {
        let actual = self.builder.func.dfg.value_type(value);
        if actual == types::I64 {
            return Ok(value);
        }
        if self.program.types.is_pointer(from) {
            return Ok(self.builder.ins().uextend(types::I64, value));
        }
        if !self.program.types.is_integer(from) {
            return Err("index is not an integer".into());
        }
        Ok(if self.program.types.is_unsigned(from) {
            self.builder.ins().uextend(types::I64, value)
        } else {
            self.builder.ins().sextend(types::I64, value)
        })
    }

    fn convert_integer_to_i64(
        &mut self,
        value: Value,
        from: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if self.program.types.is_pointer(from) {
            return Ok(value);
        }
        if !self.program.types.is_integer(from) {
            return Err(self.frontend.error(at, "switch value must be an integer"));
        }
        self.extend_to_i64(value, from, at)
    }

    fn scale_pointer_index(
        &mut self,
        index: Value,
        index_ty: TypeId,
        pointer_ty: TypeId,
    ) -> Result<Value, String> {
        let index = self.extend_to_i64(index, index_ty, 0)?;
        let size = self
            .program
            .types
            .pointee(pointer_ty)
            .and_then(|element| self.program.types.size_of(element))
            .unwrap_or(0);
        Ok(if size == 0 {
            let zero = self.builder.ins().iconst(types::I64, 0);
            zero
        } else if size == 1 {
            index
        } else {
            let stride = self.builder.ins().iconst(types::I64, size as i64);
            self.builder.ins().imul(index, stride)
        })
    }

    fn integer_compare(&mut self, cc: IntCC, signed: bool) -> IntCC {
        match cc {
            IntCC::SignedLessThan | IntCC::UnsignedLessThan => {
                if signed {
                    IntCC::SignedLessThan
                } else {
                    IntCC::UnsignedLessThan
                }
            }
            IntCC::SignedLessThanOrEqual | IntCC::UnsignedLessThanOrEqual => {
                if signed {
                    IntCC::SignedLessThanOrEqual
                } else {
                    IntCC::UnsignedLessThanOrEqual
                }
            }
            IntCC::SignedGreaterThan | IntCC::UnsignedGreaterThan => {
                if signed {
                    IntCC::SignedGreaterThan
                } else {
                    IntCC::UnsignedGreaterThan
                }
            }
            IntCC::SignedGreaterThanOrEqual | IntCC::UnsignedGreaterThanOrEqual => {
                if signed {
                    IntCC::SignedGreaterThanOrEqual
                } else {
                    IntCC::UnsignedGreaterThanOrEqual
                }
            }
            other => other,
        }
    }

    fn binary_expression(
        &mut self,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
        result_ty: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if matches!(op, BinaryOp::LogicalAnd | BinaryOp::LogicalOr) {
            let (_, address) = self.temp_slot(4, 4)?;
            let left_ty = self.ty(left);
            let value = self.eval_scalar(left)?;
            let condition = self.truthy(value, left_ty)?;
            let right_block = self.new_block();
            let short_block = self.new_block();
            let merge_block = self.new_block();
            if op == BinaryOp::LogicalAnd {
                self.builder
                    .ins()
                    .brif(condition, right_block, &[], short_block, &[]);
            } else {
                self.builder
                    .ins()
                    .brif(condition, short_block, &[], right_block, &[]);
            }
            self.terminated = true;
            self.switch_to(short_block);
            let short_value = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(op == BinaryOp::LogicalOr));
            self.builder
                .ins()
                .store(self.mem_flags, short_value, address, 0);
            self.jump_to(merge_block);
            self.switch_to(right_block);
            let right_ty = self.ty(right);
            let right_value = self.eval_scalar(right)?;
            let truth = self.truthy(right_value, right_ty)?;
            let value = self.builder.ins().uextend(types::I32, truth);
            self.builder.ins().store(self.mem_flags, value, address, 0);
            self.jump_to(merge_block);
            self.switch_to(merge_block);
            return Ok(self
                .builder
                .ins()
                .load(types::I32, self.mem_flags, address, 0));
        }

        let left_ty = self.ty(left);
        let right_ty = self.ty(right);
        let left_value = self.eval_scalar(left)?;
        let right_value = self.eval_scalar(right)?;
        let left_ir = self.builder.func.dfg.value_type(left_value);
        let right_ir = self.builder.func.dfg.value_type(right_value);

        match op {
            BinaryOp::Add | BinaryOp::Subtract => {
                // Pointer minus pointer produces an integer (`ptrdiff_t`), so this must be
                // decided from the operands rather than from the result type. The previous
                // `result_ty` test missed it and returned a raw byte distance; Lua's chained
                // table nodes store such a distance as an element count.
                if op == BinaryOp::Subtract
                    && self.program.types.is_pointer(left_ty)
                    && self.program.types.is_pointer(right_ty)
                {
                    let difference = self.builder.ins().isub(left_value, right_value);
                    let size = self
                        .program
                        .types
                        .pointee(left_ty)
                        .and_then(|element| self.program.types.size_of(element))
                        .unwrap_or(1);
                    return Ok(if size > 1 {
                        let stride = self.builder.ins().iconst(types::I64, size as i64);
                        self.builder.ins().sdiv(difference, stride)
                    } else {
                        difference
                    });
                }
                if self.program.types.is_pointer(result_ty) {
                    let left_pointer = self.program.types.is_pointer(left_ty);
                    let right_pointer = self.program.types.is_pointer(right_ty);
                    if left_pointer && right_pointer {
                        let difference = self.builder.ins().isub(left_value, right_value);
                        let size = self
                            .program
                            .types
                            .pointee(left_ty)
                            .and_then(|element| self.program.types.size_of(element))
                            .unwrap_or(1);
                        return Ok(if size > 1 {
                            let stride = self.builder.ins().iconst(types::I64, size as i64);
                            self.builder.ins().sdiv(difference, stride)
                        } else {
                            difference
                        });
                    }
                    let pointer = if left_pointer {
                        left_value
                    } else {
                        right_value
                    };
                    if left_pointer && right_pointer {
                        unreachable!();
                    }
                    let (index, index_ty) = if left_pointer {
                        (right_value, right_ty)
                    } else {
                        (left_value, left_ty)
                    };
                    let scaled = self.scale_pointer_index(index, index_ty, result_ty)?;
                    return Ok(if op == BinaryOp::Add {
                        self.builder.ins().iadd(pointer, scaled)
                    } else {
                        self.builder.ins().isub(pointer, scaled)
                    });
                }
                if self.program.types.is_float(result_ty) {
                    Ok(if op == BinaryOp::Add {
                        self.builder.ins().fadd(left_value, right_value)
                    } else {
                        self.builder.ins().fsub(left_value, right_value)
                    })
                } else {
                    Ok(if op == BinaryOp::Add {
                        self.builder.ins().iadd(left_value, right_value)
                    } else {
                        self.builder.ins().isub(left_value, right_value)
                    })
                }
            }
            BinaryOp::Multiply | BinaryOp::Divide | BinaryOp::Remainder => {
                if self.program.types.is_float(left_ty) {
                    return Ok(if op == BinaryOp::Multiply {
                        self.builder.ins().fmul(left_value, right_value)
                    } else if op == BinaryOp::Divide {
                        self.builder.ins().fdiv(left_value, right_value)
                    } else {
                        return Err(self
                            .frontend
                            .error(at, "% cannot be applied to floating point"));
                    });
                }
                let unsigned = self.program.types.is_unsigned(left_ty);
                Ok(match op {
                    BinaryOp::Multiply => self.builder.ins().imul(left_value, right_value),
                    BinaryOp::Divide => {
                        if unsigned {
                            self.builder.ins().udiv(left_value, right_value)
                        } else {
                            self.builder.ins().sdiv(left_value, right_value)
                        }
                    }
                    BinaryOp::Remainder => {
                        if unsigned {
                            self.builder.ins().urem(left_value, right_value)
                        } else {
                            self.builder.ins().srem(left_value, right_value)
                        }
                    }
                    _ => unreachable!(),
                })
            }
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                let shift = if right_ir == left_ir {
                    right_value
                } else if right_ir.bits() > left_ir.bits() {
                    self.builder.ins().ireduce(left_ir, right_value)
                } else {
                    self.builder.ins().uextend(left_ir, right_value)
                };
                Ok(match op {
                    BinaryOp::ShiftLeft => self.builder.ins().ishl(left_value, shift),
                    BinaryOp::ShiftRight => {
                        if self.program.types.is_unsigned(left_ty) {
                            self.builder.ins().ushr(left_value, shift)
                        } else {
                            self.builder.ins().sshr(left_value, shift)
                        }
                    }
                    _ => unreachable!(),
                })
            }
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => Ok(match op {
                BinaryOp::BitAnd => self.builder.ins().band(left_value, right_value),
                BinaryOp::BitOr => self.builder.ins().bor(left_value, right_value),
                _ => self.builder.ins().bxor(left_value, right_value),
            }),
            BinaryOp::Less
            | BinaryOp::LessEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterEqual
            | BinaryOp::Equal
            | BinaryOp::NotEqual => {
                let comparison = if self.program.types.is_float(left_ty) {
                    let cc = match op {
                        BinaryOp::Less => FloatCC::LessThan,
                        BinaryOp::LessEqual => FloatCC::LessThanOrEqual,
                        BinaryOp::Greater => FloatCC::GreaterThan,
                        BinaryOp::GreaterEqual => FloatCC::GreaterThanOrEqual,
                        BinaryOp::Equal => FloatCC::Equal,
                        _ => FloatCC::NotEqual,
                    };
                    self.builder.ins().fcmp(cc, left_value, right_value)
                } else {
                    let cc = match op {
                        BinaryOp::Less => IntCC::SignedLessThan,
                        BinaryOp::LessEqual => IntCC::SignedLessThanOrEqual,
                        BinaryOp::Greater => IntCC::SignedGreaterThan,
                        BinaryOp::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
                        BinaryOp::Equal => IntCC::Equal,
                        _ => IntCC::NotEqual,
                    };
                    let signed = !self.program.types.is_pointer(left_ty)
                        && !self.program.types.is_unsigned(left_ty);
                    let cc = self.integer_compare(cc, signed);
                    self.builder.ins().icmp(cc, left_value, right_value)
                };
                Ok(self.builder.ins().uextend(types::I32, comparison))
            }
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr => unreachable!(),
        }
    }

    fn assign_expression(
        &mut self,
        op: Option<BinaryOp>,
        op_ty: TypeId,
        target: ExprId,
        value: ExprId,
        at: usize,
    ) -> Result<Value, String> {
        let target_ty = self.ty(target);
        let destination = self.storage_of(target)?;
        let Some(op) = op else {
            let value = self.eval_scalar(value)?;
            self.store_location(destination, target_ty, value)?;
            return Ok(value);
        };
        if self.program.types.is_pointer(target_ty) {
            let old = self.load_location(destination, target_ty)?;
            let right = self.eval_scalar(value)?;
            let scaled = self.scale_pointer_index(right, self.ty(value), target_ty)?;
            let new = if op == BinaryOp::Add {
                self.builder.ins().iadd(old, scaled)
            } else {
                self.builder.ins().isub(old, scaled)
            };
            self.store_location(destination, target_ty, new)?;
            return Ok(new);
        }
        let old = self.load_location(destination, target_ty)?;
        let old = self.convert_scalar(old, target_ty, op_ty, at)?;
        let right_ty = self.ty(value);
        let right = self.eval_scalar(value)?;
        let result = match op {
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                let right_ir = self.builder.func.dfg.value_type(right);
                let left_ir = self.builder.func.dfg.value_type(old);
                let shift = if right_ir == left_ir {
                    right
                } else if right_ir.bits() > left_ir.bits() {
                    self.builder.ins().ireduce(left_ir, right)
                } else {
                    self.builder.ins().uextend(left_ir, right)
                };
                if op == BinaryOp::ShiftLeft {
                    self.builder.ins().ishl(old, shift)
                } else if self.program.types.is_unsigned(op_ty) {
                    self.builder.ins().ushr(old, shift)
                } else {
                    self.builder.ins().sshr(old, shift)
                }
            }
            _ => {
                let right = self.convert_scalar(right, right_ty, op_ty, at)?;
                if self.program.types.is_float(op_ty) {
                    match op {
                        BinaryOp::Add => self.builder.ins().fadd(old, right),
                        BinaryOp::Subtract => self.builder.ins().fsub(old, right),
                        BinaryOp::Multiply => self.builder.ins().fmul(old, right),
                        BinaryOp::Divide => self.builder.ins().fdiv(old, right),
                        _ => {
                            return Err(self
                                .frontend
                                .error(at, "invalid floating compound assignment"));
                        }
                    }
                } else {
                    let unsigned = self.program.types.is_unsigned(op_ty);
                    match op {
                        BinaryOp::Add => self.builder.ins().iadd(old, right),
                        BinaryOp::Subtract => self.builder.ins().isub(old, right),
                        BinaryOp::Multiply => self.builder.ins().imul(old, right),
                        BinaryOp::Divide => {
                            if unsigned {
                                self.builder.ins().udiv(old, right)
                            } else {
                                self.builder.ins().sdiv(old, right)
                            }
                        }
                        BinaryOp::Remainder => {
                            if unsigned {
                                self.builder.ins().urem(old, right)
                            } else {
                                self.builder.ins().srem(old, right)
                            }
                        }
                        BinaryOp::BitAnd => self.builder.ins().band(old, right),
                        BinaryOp::BitOr => self.builder.ins().bor(old, right),
                        BinaryOp::BitXor => self.builder.ins().bxor(old, right),
                        _ => unreachable!(),
                    }
                }
            }
        };
        let result = self.convert_scalar(result, op_ty, target_ty, at)?;
        self.store_location(destination, target_ty, result)?;
        Ok(result)
    }

    fn inc_dec(
        &mut self,
        target: ExprId,
        delta: i32,
        prefix: bool,
        at: usize,
    ) -> Result<Value, String> {
        let target_ty = self.ty(target);
        let destination = self.storage_of(target)?;
        let old = self.load_location(destination, target_ty)?;
        let new = match self.program.types.kind(target_ty).clone() {
            TypeKind::Pointer(_) => {
                let size = self
                    .program
                    .types
                    .pointee(target_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .unwrap_or(0);
                self.builder
                    .ins()
                    .iadd_imm_s(old, i64::from(delta) * size as i64)
            }
            TypeKind::Float => {
                let one = self.builder.ins().f32const(delta as f32);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::Double => {
                let one = self.builder.ins().f64const(delta as f64);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::LongDouble => {
                let one = self.builder.ins().f64const(delta as f64);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::Bool => self.builder.ins().iconst(types::I8, i64::from(delta > 0)),
            _ => self.builder.ins().iadd_imm_s(old, i64::from(delta)),
        };
        self.store_location(destination, target_ty, new)?;
        let _ = at;
        Ok(if prefix { new } else { old })
    }

    fn emit_call(&mut self, callee: ExprId, arguments: &[ExprId]) -> Result<Option<Value>, String> {
        let callee_expr = self.expr(callee);
        let callee_ty = callee_expr.ty;
        let TypeKind::Pointer(pointee) = self.program.types.kind(callee_ty).clone() else {
            return Err(self
                .frontend
                .error(callee_expr.offset, "called object is not callable"));
        };
        let TypeKind::Function(function_type) = self.program.types.kind(pointee).clone() else {
            return Err(self
                .frontend
                .error(callee_expr.offset, "called object is not callable"));
        };
        let direct_function = self.direct_function_id(callee);
        // Keep the existing evaluation order for function pointers and other
        // indirect callees: the callee expression is evaluated before the
        // arguments.  A direct function designator is a pure address and can
        // be turned into a direct call once the ABI plan is known.
        let mut target = if direct_function.is_none() {
            Some(self.eval_scalar(callee)?)
        } else {
            None
        };
        let argument_types: Vec<TypeId> = arguments
            .iter()
            .map(|argument| self.ty(*argument))
            .collect();
        for (argument, argument_ty) in arguments.iter().zip(&argument_types) {
            if self.program.types.is_void(*argument_ty)
                || self.program.types.is_aggregate(*argument_ty)
                    && !self.program.types.is_record(*argument_ty)
            {
                return Err(self.frontend.error(
                    self.program.expr(*argument).offset,
                    "cannot pass this argument by value",
                ));
            }
        }
        let direct_name = direct_function.map(|id| self.program.functions[id].name.clone());
        let plan = self.abi.call_plan(
            self.module,
            &self.program.types,
            &function_type,
            &argument_types,
            direct_name.as_deref(),
        )?;
        let direct_function = direct_function.filter(|function_id| {
            let eligible = !function_type.variadic
                && plan.variadic_call.is_none()
                && plan.hidden_arguments.is_empty()
                && self
                    .module
                    .declarations()
                    .get_function_decl(self.functions[*function_id])
                    .signature
                    == plan.signature;
            eligible
        });
        let abi::CallPlan {
            signature: raw_signature,
            arguments: argument_plans,
            result: result_plan,
            sret,
            hidden_arguments,
            variadic_call,
        } = plan;
        if argument_plans.len() != arguments.len() {
            return Err(format!(
                "ABI call plan has {} arguments for {} source arguments",
                argument_plans.len(),
                arguments.len()
            ));
        }
        if direct_function.is_none() && target.is_none() {
            target = Some(self.eval_scalar(callee)?);
        }
        let result_address = if let Some(size) = result_plan.aggregate_size() {
            let align = self.program.types.align_of(function_type.result).max(1);
            Some(self.temp_slot(size, align)?.1)
        } else {
            None
        };

        let mut values = Vec::with_capacity(raw_signature.params.len());
        if sret {
            values.push(
                result_address.ok_or_else(|| "missing aggregate result storage".to_string())?,
            );
        }
        for (argument, argument_plan) in arguments.iter().zip(&argument_plans) {
            let argument_ty = self.ty(*argument);
            match argument_plan.kind {
                CallArgumentKind::Normal => match &argument_plan.value {
                    ValuePlan::Scalar => {
                        let value = self.eval_scalar(*argument)?;
                        let ir_ty = self.ir_type(argument_ty)?;
                        if self.builder.func.dfg.value_type(value) != ir_ty {
                            return Err("internal argument type mismatch".into());
                        }
                        values.push(value);
                    }
                    ValuePlan::Direct { parts, .. } => {
                        let source = self.addr(*argument)?;
                        for part in parts {
                            values.push(self.load_aggregate_part(source, part)?);
                        }
                    }
                    ValuePlan::Indirect { size } => {
                        let source = self.addr(*argument)?;
                        let align = self.program.types.align_of(argument_ty).max(1);
                        let (_, copy) = self.temp_slot(*size, align)?;
                        self.copy_bytes(copy, 0, source, 0, *size)?;
                        values.push(copy);
                    }
                    ValuePlan::Stack {
                        size,
                        align,
                        padding,
                    } => {
                        self.push_stack_argument(&mut values, *argument, *size, *align, *padding)?;
                    }
                },
                CallArgumentKind::VariadicSlot => match &argument_plan.value {
                    ValuePlan::Scalar => {
                        let value = self.eval_scalar(*argument)?;
                        let value = self.abi.convert_variadic_scalar(
                            &mut self.builder,
                            &self.program.types,
                            value,
                            argument_ty,
                        )?;
                        values.push(value);
                    }
                    ValuePlan::Direct { parts, .. } => {
                        if parts.len() != 1 {
                            return Err(
                                "variadic direct aggregate requires a single ABI part".into()
                            );
                        }
                        let source = self.addr(*argument)?;
                        let bits = self.load_aggregate_part(source, &parts[0])?;
                        let value = self.extend_aggregate_bits(bits)?;
                        values.push(value);
                    }
                    ValuePlan::Indirect { size } => {
                        let source = self.addr(*argument)?;
                        let align = self.program.types.align_of(argument_ty).max(1);
                        let (_, copy) = self.temp_slot(*size, align)?;
                        self.copy_bytes(copy, 0, source, 0, *size)?;
                        values.push(copy);
                    }
                    ValuePlan::Stack {
                        size,
                        align,
                        padding,
                    } => {
                        self.push_stack_argument(&mut values, *argument, *size, *align, *padding)?;
                    }
                },
            }
        }
        for hidden in hidden_arguments {
            match hidden {
                HiddenArgument::StackPointer => {
                    let pointer_ty = self.ptr_ty();
                    values.push(self.builder.ins().get_stack_pointer(pointer_ty));
                }
            }
        }
        if values.len() != raw_signature.params.len() {
            return Err(format!(
                "ABI call plan expects {} physical arguments but lowered {}",
                raw_signature.params.len(),
                values.len()
            ));
        }
        let call = if let Some(function_id) = direct_function {
            let function_id = self.functions[function_id];
            let callee = self
                .module
                .declare_func_in_func(function_id, self.builder.func);
            // A direct call can use a PC-relative relocation even when the
            // target is imported or preemptible (ELF PLT32 / COFF REL32).
            // Function-address references keep Cranelift's conservative
            // distance so their semantics stay unchanged.
            self.builder.func.dfg.ext_funcs[callee].colocated = true;
            self.builder.ins().call(callee, &values)
        } else {
            let target = target.ok_or_else(|| "call is missing its target".to_string())?;
            match variadic_call {
                Some(VariadicCallPlan::SystemV { vector_registers }) => self
                    .emit_systemv_variadic_call(raw_signature, &values, target, vector_registers)?,
                None => {
                    let signature = self.builder.func.import_signature(raw_signature);
                    self.builder.ins().call_indirect(signature, target, &values)
                }
            }
        };
        match result_plan {
            ValuePlan::Scalar if self.program.types.is_void(function_type.result) => Ok(None),
            ValuePlan::Scalar => {
                let results = self.builder.inst_results(call);
                Ok(results.first().copied())
            }
            ValuePlan::Direct { parts, .. } => {
                let returned = self.builder.inst_results(call).to_vec();
                if returned.len() != parts.len() {
                    return Err(format!(
                        "ABI call plan expects {} return parts but lowered {}",
                        parts.len(),
                        returned.len()
                    ));
                }
                let address =
                    result_address.ok_or_else(|| "missing aggregate result storage".to_string())?;
                for (part, value) in parts.iter().zip(returned) {
                    self.store_aggregate_part(address, part, value)?;
                }
                Ok(Some(address))
            }
            ValuePlan::Indirect { .. } => Ok(result_address),
            ValuePlan::Stack { .. } => {
                Err("aggregate call results cannot be returned on the stack".into())
            }
        }
    }

    fn push_stack_argument(
        &mut self,
        values: &mut Vec<Value>,
        argument: ExprId,
        size: usize,
        align: usize,
        padding: usize,
    ) -> Result<(), String> {
        if padding > 0 {
            let (_, pad) = self.temp_slot(padding, 8)?;
            self.zero_range(pad, 0, padding)?;
            values.push(pad);
        }
        let rounded = size.max(1).div_ceil(8).saturating_mul(8);
        let (_, copy) = self.temp_slot(rounded, align.max(8))?;
        self.zero_range(copy, 0, rounded)?;
        let source = self.addr(argument)?;
        self.copy_bytes(copy, 0, source, 0, size)?;
        values.push(copy);
        Ok(())
    }

    fn emit_systemv_variadic_call(
        &mut self,
        signature: ir::Signature,
        values: &[Value],
        target: Value,
        vector_registers: usize,
    ) -> Result<ir::Inst, String> {
        if vector_registers > 8 {
            return Err("System V variadic call uses more than eight vector registers".into());
        }
        let name = format!(
            ".rcc.vararg.{}.{}",
            self.function_id, self.variadic_thunk_counter
        );
        self.variadic_thunk_counter += 1;
        let thunk = self
            .module
            .declare_function(&name, Linkage::Local, &signature)
            .map_err(|error| format!("cannot declare System V variadic thunk: {error}"))?;
        let bytes = [0xB8, vector_registers as u8, 0, 0, 0, 0x41, 0xFF, 0xE7];
        self.module
            .define_function_bytes(thunk, 1, &bytes, &[])
            .map_err(|error| format!("cannot define System V variadic thunk: {error}"))?;
        let thunk = self.module.declare_func_in_func(thunk, self.builder.func);
        let pointer_ty = self.ptr_ty();
        let saved = self.builder.ins().get_pinned_reg(pointer_ty);
        self.builder.ins().set_pinned_reg(target);
        let call = self.builder.ins().call(thunk, values);
        self.builder.ins().set_pinned_reg(saved);
        Ok(call)
    }

    fn direct_function_id(&self, expression: ExprId) -> Option<FunctionId> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Function(id) => Some(id),
            hir::ExprKind::Decay(inner) | hir::ExprKind::Cast(inner) => {
                self.direct_function_id(inner)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_env;
    use crate::frontend::{self, MacroOp, ParseOptions};
    use crate::lower;
    use crate::platform::{AbiKind, Platform, TargetSpec};
    use object::{Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol};
    use std::path::{Path, PathBuf};

    static LINUX_TARGET: TargetSpec = TargetSpec::LINUX_X64_GNU;

    struct LinuxTestPlatform {
        include_paths: Vec<PathBuf>,
    }

    impl Platform for LinuxTestPlatform {
        fn name(&self) -> &'static str {
            "linux-test"
        }

        fn target(&self) -> &TargetSpec {
            &LINUX_TARGET
        }

        fn supports_target(&self, target: &str) -> bool {
            target == LINUX_TARGET.triple
        }

        fn target_macros(&self) -> String {
            "#define __linux__ 1\n".to_string()
        }

        fn include_paths(&self) -> &[PathBuf] {
            &self.include_paths
        }

        fn link(
            &self,
            _inputs: &[PathBuf],
            _output: &Path,
            _extra_arguments: &[String],
        ) -> Result<(), String> {
            Err("the object-generation test does not link".into())
        }

        fn disassemble(&self, _object: &Path) -> Result<String, String> {
            Err("the object-generation test does not disassemble".into())
        }

        fn object_extension(&self) -> &'static str {
            "o"
        }

        fn default_executable_name(&self) -> &'static str {
            "a.out"
        }
    }

    fn compile_linux(source: &str) -> Vec<u8> {
        compile_linux_with_includes(source, Vec::new())
    }

    fn compile_linux_with_includes(source: &str, include_paths: Vec<PathBuf>) -> Vec<u8> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("linux-abi.c");
        std::fs::write(&path, source).unwrap();
        let object =
            try_compile_linux_path(&path, include_paths, &ParseOptions::default()).unwrap();
        if let Some(output) = std::env::var_os("RCC_TEST_KEEP_ELF") {
            std::fs::write(output, &object).unwrap();
        }
        object
    }

    fn try_compile_linux_path(
        path: &Path,
        include_paths: Vec<PathBuf>,
        parse_options: &ParseOptions,
    ) -> Result<Vec<u8>, String> {
        let platform = LinuxTestPlatform { include_paths };
        let compiler = compiler_env::current();
        let frontend =
            frontend::parse_with_options(path, parse_options, &platform, compiler.as_ref())?;
        let program = lower::lower(&frontend, &platform)?;
        let options = Options {
            opt_level: "none".into(),
            target: LINUX_TARGET.triple.into(),
            abi: AbiKind::SystemVX64,
            unwind: UnwindPolicy::SystemVEhFrame,
        };
        CraneliftBackend.emit_object(&frontend, &program, &options)
    }

    fn fixture_include_paths() -> Option<Vec<PathBuf>> {
        let gcc_include = std::env::var_os("RCC_TEST_GCC_INCLUDE")?;
        let sysroot = PathBuf::from(std::env::var_os("RCC_TEST_LINUX_SYSROOT")?);
        Some(vec![
            PathBuf::from(gcc_include),
            sysroot.join("usr/include/x86_64-linux-gnu"),
            sysroot.join("usr/include"),
        ])
    }

    #[test]
    fn emits_elf_objects_with_eh_frame_and_variadic_thunks() {
        let object = compile_linux(
            r#"
typedef __builtin_va_list va_list;
typedef struct Pair { long a; long b; } Pair;
typedef struct Mix { int i; double d; } Mix;
typedef struct Big { long a; long b; long c; } Big;
typedef struct LD { long double value; } LD;

Pair take_pair(Pair p) { p.a += 1; return p; }
Mix take_mix(Mix m) { m.i += 1; return m; }
Big take_big(Big b) { b.a += 1; return b; }
long take_ld(LD value) { return (long)sizeof(value); }
long take_aligned(int a1, int a2, int a3, int a4, int a5, int a6, int a7, LD value) {
    return (long)sizeof(value) + a1 + a2 + a3 + a4 + a5 + a6 + a7;
}

Pair call_pair(Pair p) { return take_pair(p); }
Big call_big(Big b) { return take_big(b); }

long sum_variadic(int n, ...) {
    va_list ap;
    int total = 0;
    __builtin_va_start(ap, n);
    for (int i = 0; i < n; i++)
        total += __builtin_va_arg(ap, int);
    __builtin_va_end(ap);
    return total;
}

long copy_variadic(int first, ...) {
    va_list ap, copy;
    __builtin_va_start(ap, first);
    __builtin_va_copy(copy, ap);
    long a = __builtin_va_arg(ap, int);
    long b = __builtin_va_arg(copy, int);
    __builtin_va_end(ap);
    __builtin_va_end(copy);
    return a + b;
}

Pair first_pair(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    Pair pair = __builtin_va_arg(ap, Pair);
    __builtin_va_end(ap);
    return pair;
}

double first_double(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    double value = __builtin_va_arg(ap, double);
    __builtin_va_end(ap);
    return value;
}

Big first_big(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    Big value = __builtin_va_arg(ap, Big);
    __builtin_va_end(ap);
    return value;
}

long call_variadic(void) {
    return sum_variadic(7, 1, 2, 3, 4, 5, 6, 7);
}

Pair call_pair_variadic(Pair p) { return first_pair(1, p); }
double call_double_variadic(void) { return first_double(1, 2.5); }
Big call_big_variadic(Big b) { return first_big(1, b); }
"#,
        );

        let file = object::File::parse(&*object).unwrap();
        assert_eq!(file.format(), BinaryFormat::Elf);
        assert_eq!(file.architecture(), Architecture::X86_64);
        assert!(
            file.section_by_name(".text")
                .is_some_and(|section| { section.data().is_ok_and(|data| !data.is_empty()) })
        );
        assert!(
            file.section_by_name(".eh_frame")
                .and_then(|section| section.data().ok())
                .is_some_and(|data| !data.is_empty())
        );
        assert!(file.section_by_name(".note.GNU-stack").is_some());
        assert!(file.section_by_name(".pdata").is_none());
        assert!(file.section_by_name(".xdata").is_none());

        let thunk = file
            .symbols()
            .find(|symbol| {
                symbol
                    .name()
                    .ok()
                    .is_some_and(|name| name.starts_with(".rcc.vararg."))
            })
            .expect("a System V variadic call should define a raw thunk");
        assert_eq!(thunk.size(), 8);
        let section = file
            .section_by_index(thunk.section_index().unwrap())
            .unwrap();
        let data = section.data().unwrap();
        let address = thunk.address() as usize;
        let bytes = &data[address..address + 8];
        assert_eq!(bytes[0], 0xB8);
        assert!(bytes[1] <= 8);
        assert_eq!(&bytes[5..], &[0x41, 0xFF, 0xE7]);
    }

    #[test]
    fn emits_elf_hello_object_for_linking() {
        let object = compile_linux(
            r#"
extern int puts(const char *);
int main(void) { return puts("hello from rcc"); }
"#,
        );
        let file = object::File::parse(&*object).unwrap();
        assert_eq!(file.format(), BinaryFormat::Elf);
        assert!(file.symbol_by_name("main").is_some());
        assert!(
            file.symbols()
                .any(|symbol| symbol.name().ok() == Some("puts"))
        );
        assert!(file.section_by_name(".eh_frame").is_some());
    }

    #[test]
    fn emits_elf_objects_with_dense_and_sparse_switches() {
        let object = compile_linux(
            r#"
int dense(int value) {
    switch (value) {
    case -2: return 1;
    case -1: return 2;
    case 0: return 3;
    case 1: return 4;
    case 2: return 5;
    default: return -1;
    }
}

int sparse(int value) {
    switch (value) {
    case 1: return 1;
    case 1000: return 2;
    case 1000000: return 3;
    default: return -1;
    }
}

int wide(long long value) {
    switch (value) {
    case 0: return 1;
    case 1: return 2;
    case 2: return 3;
    case 3: return 4;
    default: return 0;
    }
}
"#,
        );
        let file = object::File::parse(&*object).unwrap();
        assert_eq!(file.format(), BinaryFormat::Elf);
        assert_eq!(file.architecture(), Architecture::X86_64);
        for name in ["dense", "sparse", "wide"] {
            assert!(file.symbol_by_name(name).is_some(), "missing {name}");
        }
        assert!(file.section_by_name(".eh_frame").is_some());
    }

    #[test]
    fn emits_elf_objects_with_direct_label_table_dispatch() {
        let object = compile_linux(
            r#"
int dispatch(int index) {
    static const void *const table[] = { &&first, &&second, &&third };
    goto *table[index];
first: return 10;
second: return 20;
third: return 30;
}

int call_dispatch(int index) { return dispatch(index); }
"#,
        );
        let file = object::File::parse(&*object).unwrap();
        assert_eq!(file.format(), BinaryFormat::Elf);
        assert!(file.symbol_by_name("dispatch").is_some());
        let table = file
            .symbols()
            .find(|symbol| {
                symbol
                    .name()
                    .ok()
                    .is_some_and(|name| name.contains("__rcc_static_dispatch_table"))
            })
            .expect("the static label table should be emitted");
        for section in file.sections() {
            for (_, relocation) in section.relocations() {
                if let object::RelocationTarget::Symbol(target) = relocation.target() {
                    assert_ne!(
                        target,
                        table.index(),
                        "direct dispatch must not load the label table"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a local Linux sysroot; set RCC_TEST_LINUX_SYSROOT and RCC_TEST_GCC_INCLUDE"]
    fn compiles_linux_system_headers_when_a_fixture_is_configured() {
        let Some(include_paths) = fixture_include_paths() else {
            return;
        };
        let object = compile_linux_with_includes(
            r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>
#include <limits.h>
#include <float.h>
#include <math.h>
#include <setjmp.h>
#include <sys/stat.h>

static jmp_buf jump_state;
int main(void) {
    struct stat st;
    int jumped = setjmp(jump_state);
    if (jumped == 0) {
        if (stat(".", &st) != 0)
            return 2;
        longjmp(jump_state, 7);
    }
    printf("%d %.2f %g\n", (int)sizeof(size_t), 1.5, DBL_MAX);
    return jumped == 7 ? 0 : 3;
}
"#,
            include_paths,
        );
        let file = object::File::parse(&*object).unwrap();
        assert_eq!(file.format(), BinaryFormat::Elf);
    }

    #[test]
    #[ignore = "requires a local Linux sysroot and RCC_TEST_LUA_SRC"]
    fn compiles_lua_linux_sources_when_a_fixture_is_configured() {
        let Some(include_paths) = fixture_include_paths() else {
            return;
        };
        let Some(lua_source) = std::env::var_os("RCC_TEST_LUA_SRC") else {
            return;
        };
        let lua_source = PathBuf::from(lua_source);
        let object_directory = std::env::var_os("RCC_TEST_LUA_OBJECT_DIR").map(PathBuf::from);
        let mut options = ParseOptions::default();
        options
            .macro_ops
            .push(MacroOp::Define("LUA_USE_LINUX".into()));

        let mut sources: Vec<_> = std::fs::read_dir(&lua_source)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "c"))
            .filter(|path| path.file_name().is_some_and(|name| name != "ltests.c"))
            .collect();
        sources.sort();
        let mut failures = Vec::new();
        let mut compiled = 0;
        for source in &sources {
            match try_compile_linux_path(source, include_paths.clone(), &options) {
                Ok(object) => {
                    compiled += 1;
                    if let Some(directory) = &object_directory {
                        std::fs::create_dir_all(directory).unwrap();
                        let name = source.file_stem().unwrap().to_os_string();
                        let output = directory.join(name).with_extension("o");
                        std::fs::write(output, object).unwrap();
                    }
                }
                Err(error) => failures.push(format!("{}: {error}", source.display())),
            }
        }
        eprintln!("compiled {compiled} of {} Lua Linux sources", sources.len());
        assert!(
            failures.is_empty(),
            "{} Lua sources failed:\n{}",
            failures.len(),
            failures
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(compiled >= 30);
    }
}
