use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::{
    self, Block, BlockArg, InstBuilder, JumpTableData, MemFlagsData, StackSlot, StackSlotData,
    StackSlotKind, TrapCode, UserFuncName, Value,
    condcodes::{FloatCC, IntCC},
    types,
};
use cranelift_codegen::settings::Configurable;
use cranelift_codegen::{isa, settings};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::frontend::Frontend;
use crate::ir::types::{BitField, Qualifiers, TypeId, TypeKind};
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

mod analysis;
mod calls;
mod cleanup;
mod emitter;
mod expressions;
mod function;
mod memory;
mod operations;
mod statements;
#[cfg(test)]
mod tests;
mod variadic;

use analysis::{FunctionAnalysis, analyze_function, readonly_label_tables};
use function::define_function;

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
    flags
        .set("is_pic", &options.pic.to_string())
        .map_err(|error| format!("cannot configure position-independent code: {error}"))?;
    let tls_model = if options.target.contains("windows") {
        "coff"
    } else if options.target.contains("linux") {
        "elf_gd"
    } else {
        "none"
    };
    flags
        .set("tls_model", tls_model)
        .map_err(|error| format!("invalid TLS model: {error}"))?;
    if options.target.contains("windows") {
        // Windows grows the stack through guard pages, so a function whose
        // frame crosses a page boundary must touch each page before moving the
        // stack pointer past it. Use Cranelift's inline probe sequence so no
        // helper symbol is required from the linker or C runtime.
        flags
            .set("enable_probestack", "true")
            .map_err(|error| format!("cannot enable stack probing: {error}"))?;
        flags
            .set("probestack_strategy", "inline")
            .map_err(|error| format!("cannot select inline stack probing: {error}"))?;
    }
    // Computed-goto dispatch loops are huge irreducible loops with many local
    // stack slots. Hoisting their address computations to the loop preheader
    // keeps dozens of stack addresses live across the interpreter iteration,
    // which costs far more in spills than LICM recovers. Keep LICM enabled
    // everywhere else in the translation unit.
    let has_computed_goto = program
        .stmts
        .iter()
        .any(|stmt| matches!(stmt.kind, StmtKind::ComputedGoto(_)));
    if has_computed_goto {
        flags
            .set("enable_licm", "false")
            .map_err(|error| format!("cannot disable LICM: {error}"))?;
    }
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

    let referenced_functions = referenced_functions(program);
    let referenced_globals = referenced_globals(program);
    let mut function_ids = Vec::with_capacity(program.functions.len());
    for (function_id, function) in program.functions.iter().enumerate() {
        if function.body.is_none() && !referenced_functions.contains(&function_id) {
            function_ids.push(None);
            continue;
        }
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
        function_ids.push(Some(id));
    }

    // Declare all data objects before defining any initializer: a static initializer can
    // refer to a global declared later in the translation unit.
    let mut data_ids = Vec::with_capacity(program.globals.len());
    for (global_id, global) in program.globals.iter().enumerate() {
        if !global.defined && !referenced_globals.contains(&global_id) {
            data_ids.push(None);
            continue;
        }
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
            .declare_data(&global.name, linkage, true, global.is_thread_local)
            .map_err(|error| {
                frontend.error(
                    global.offset,
                    format!("cannot declare {}: {error}", global.name),
                )
            })?;
        data_ids.push(Some(id));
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
        let align = program
            .types
            .align_of(global.ty)
            .max(global.align.unwrap_or(0))
            .max(1);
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
                        let target_id = data_ids[*target]
                            .ok_or_else(|| "missing initializer data symbol".to_string())?;
                        let symbol = module.declare_data_in_data(target_id, &mut description);
                        description.write_data_addr(
                            relocation.offset as u32,
                            symbol,
                            relocation.addend,
                        );
                    }
                    RelocTarget::Function(target) => {
                        let target_id = function_ids[*target]
                            .ok_or_else(|| "missing initializer function symbol".to_string())?;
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
        } else if global.is_thread_local {
            // The object writer below does not implement the uninitialized TLS
            // section. An explicit zero byte image keeps the object in the
            // initialized TLS section and is still zero-initialized on load.
            description.define(vec![0u8; size].into_boxed_slice());
        } else {
            description.define_zeroinit(size);
        }
        description.set_align(align as u64);
        module
            .define_data(
                data_ids[global_id].ok_or_else(|| "missing defined data symbol".to_string())?,
                &description,
            )
            .map_err(|error| {
                frontend.error(
                    global.offset,
                    format!("cannot emit {}: {error}", global.name),
                )
            })?;
    }

    let promotions: Vec<Option<FunctionAnalysis>> = program
        .functions
        .iter()
        .map(|function| function.body.map(|_| analyze_function(program, function)))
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

fn referenced_functions(program: &hir::Program) -> HashSet<FunctionId> {
    let mut referenced = HashSet::new();
    for expression in &program.exprs {
        if let hir::ExprKind::Function(function) = expression.kind {
            referenced.insert(function);
        }
    }
    for global in &program.globals {
        if let Some(initializer) = &global.init {
            for relocation in &initializer.relocations {
                if let RelocTarget::Function(function) = &relocation.target {
                    referenced.insert(*function);
                }
            }
        }
    }
    referenced
}

fn referenced_globals(program: &hir::Program) -> HashSet<GlobalId> {
    let mut referenced = HashSet::new();
    for expression in &program.exprs {
        if let hir::ExprKind::Global(global) = expression.kind {
            referenced.insert(global);
        }
    }
    for global in &program.globals {
        if let Some(initializer) = &global.init {
            for relocation in &initializer.relocations {
                if let RelocTarget::Global(target) = &relocation.target {
                    referenced.insert(*target);
                }
            }
        }
    }
    referenced
}

fn define_string_data(module: &mut ObjectModule, bytes: &[u8]) -> Result<DataId, String> {
    let id = module
        .declare_anonymous_data(false, false)
        .map_err(|error| format!("cannot declare string data: {error}"))?;
    let mut bytes = bytes.to_vec();
    bytes.push(0);
    let mut description = DataDescription::new();
    description.define(bytes.into_boxed_slice());
    // String literals are also used for wide and Unicode character arrays;
    // keep every literal at a sufficient alignment for those element types.
    description.set_align(16);
    module
        .define_data(id, &description)
        .map_err(|error| format!("cannot emit string data: {error}"))?;
    Ok(id)
}
