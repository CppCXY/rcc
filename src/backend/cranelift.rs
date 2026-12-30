use std::collections::HashMap;

use cranelift_codegen::ir::{
    self, Block, InstBuilder, JumpTableData, MemFlagsData, StackSlot, StackSlotData, StackSlotKind,
    TrapCode, UserFuncName, Value,
    condcodes::{FloatCC, IntCC},
    types,
};
use cranelift_codegen::settings::Configurable;
use cranelift_codegen::{isa, settings};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::frontend::Frontend;
use crate::ir::types::{TypeId, TypeKind};
use crate::ir::{
    self as hir, BinaryOp, Expr, ExprId, FunctionId, GlobalId, InitOp, Initializer, LocalId,
    LocalStorage, RelocTarget, StmtId, StmtKind, UnaryOp,
};

use super::abi::{
    self, Abi, CallArgumentKind, HiddenArgument, VaArgPlan, ValuePart, ValuePlan,
    VariadicProloguePlan,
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
    let isa = isa::lookup_by_name(&options.target)
        .map_err(|error| format!("cannot select target: {error}"))?
        .finish(settings::Flags::new(flags))
        .map_err(|error| format!("cannot configure target: {error}"))?;
    let builder = ObjectBuilder::new(isa, "rcc", default_libcall_names())
        .map_err(|error| format!("cannot create object builder: {error}"))?;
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

    let mut unwind_records = Vec::new();
    for (function_id, function) in program.functions.iter().enumerate() {
        if function.body.is_none() {
            continue;
        }
        if let Some(function_unwind) = define_function(
            frontend,
            program,
            &function_ids,
            &data_ids,
            &mut module,
            function_id,
            function,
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
        };

        let mut argument_index = usize::from(function_plan.sret);
        if function_plan.sret {
            emitter.return_pointer = Some(*arguments.first().ok_or_else(|| {
                "aggregate-returning function is missing its return pointer".to_string()
            })?);
        }
        for (local, plan) in function.parameters.iter().zip(&function_plan.parameters) {
            let slot = emitter.slot_for(*local)?;
            let ptr_type = emitter.ptr_ty();
            let address = emitter.builder.ins().stack_addr(ptr_type, slot, 0);
            let ty = program.locals[*local].ty;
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
            }
        }
        if let Some(variadic) = &function_plan.variadic {
            let ptr_type = emitter.ptr_ty();
            let frame = emitter.builder.ins().get_frame_pointer(ptr_type);
            for spill in &variadic.spills {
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

        emitter.statement(body)?;
        emitter.finish(function, result)?;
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

struct Emitter<'a, 'b> {
    frontend: &'a Frontend,
    program: &'a hir::Program,
    functions: &'a [FuncId],
    data_ids: &'a [DataId],
    module: &'a mut ObjectModule,
    builder: FunctionBuilder<'b>,
    mem_flags: MemFlagsData,
    slots: HashMap<LocalId, StackSlot>,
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
                let expression_ty = self.ty(expression);
                let target = self.eval_scalar(expression)?;
                let target = self.convert_integer_to_i64(target, expression_ty, 0)?;
                let base = self
                    .builder
                    .ins()
                    .iconst(types::I64, self.label_base as i64);
                let target = self.builder.ins().isub(target, base);
                let index = self.builder.ins().ireduce(types::I32, target);
                let trap_block = self.new_block();
                let targets = self
                    .label_targets
                    .iter()
                    .map(|block| self.builder.func.dfg.block_call(*block, &[]))
                    .collect::<Vec<_>>();
                let default = self.builder.func.dfg.block_call(trap_block, &[]);
                let data = JumpTableData::new(default, &targets);
                let table = self.builder.create_jump_table(data);
                self.builder.ins().br_table(index, table);
                self.terminated = true;
                self.switch_to(trap_block);
                self.builder.ins().trap(TrapCode::unwrap_user(1));
                self.terminated = true;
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
        for (case_value, label) in cases {
            let target = *self
                .labels
                .get(label)
                .ok_or_else(|| format!("missing case label block {label}"))?;
            let next = self.new_block();
            let condition = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::Equal, value, *case_value);
            self.builder.ins().brif(condition, target, &[], next, &[]);
            self.terminated = true;
            self.switch_to(next);
        }
        if let Some(default) = default {
            let target = *self
                .labels
                .get(default)
                .ok_or_else(|| format!("missing default label block {default}"))?;
            self.jump_to(target);
        } else {
            self.jump_to(end_block);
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
        }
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
            hir::ExprKind::Local(_)
            | hir::ExprKind::Global(_)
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
        Ok(self
            .builder
            .ins()
            .load(part.ir_type, self.mem_flags, address, offset))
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
        self.builder
            .ins()
            .store(self.mem_flags, value, address, offset);
        Ok(())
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
        let destination = self.addr(target)?;
        let Some(op) = op else {
            let value = self.eval_scalar(value)?;
            self.store_at(destination, 0, target_ty, value)?;
            return Ok(value);
        };
        if self.program.types.is_pointer(target_ty) {
            let old = self.load_at(destination, 0, target_ty)?;
            let right = self.eval_scalar(value)?;
            let scaled = self.scale_pointer_index(right, self.ty(value), target_ty)?;
            let new = if op == BinaryOp::Add {
                self.builder.ins().iadd(old, scaled)
            } else {
                self.builder.ins().isub(old, scaled)
            };
            self.store_at(destination, 0, target_ty, new)?;
            return Ok(new);
        }
        let old = self.load_at(destination, 0, target_ty)?;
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
        self.store_at(destination, 0, target_ty, result)?;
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
        let destination = self.addr(target)?;
        let old = self.load_at(destination, 0, target_ty)?;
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
        self.store_at(destination, 0, target_ty, new)?;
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
        let target = self.eval_scalar(callee)?;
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
        let direct_name = self.direct_function_name(callee);
        let plan = self.abi.call_plan(
            self.module,
            &self.program.types,
            &function_type,
            &argument_types,
            direct_name.as_deref(),
        )?;
        let abi::CallPlan {
            signature: raw_signature,
            arguments: argument_plans,
            result: result_plan,
            sret,
            hidden_arguments,
        } = plan;
        if argument_plans.len() != arguments.len() {
            return Err(format!(
                "ABI call plan has {} arguments for {} source arguments",
                argument_plans.len(),
                arguments.len()
            ));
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
        let signature = self.builder.func.import_signature(raw_signature);
        let call = self.builder.ins().call_indirect(signature, target, &values);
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
        }
    }

    fn direct_function_name(&self, expression: ExprId) -> Option<String> {
        let node = self.expr(expression);
        let inner = match node.kind {
            hir::ExprKind::Decay(inner) | hir::ExprKind::Cast(inner) => inner,
            _ => return None,
        };
        let inner = self.expr(inner);
        match inner.kind {
            hir::ExprKind::Function(id) => Some(self.program.functions[id].name.clone()),
            _ => None,
        }
    }
}
