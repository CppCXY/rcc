//! C calling-convention plans consumed by the generic Cranelift backend.
//!
//! The source-level HIR deliberately keeps C types. Each backend ABI turns a
//! value into physical parameter/return parts, and the generic emitter only
//! materializes those plans. Windows x64 and System V x64 currently have
//! modules behind this API; Apple AArch64 will add its own.

use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{self, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;
use cranelift_object::ObjectModule;

use crate::ir::types::{FunctionType, TypeId, TypeTable};
use crate::platform::AbiKind;

mod systemv_x64;
mod windows_x64;

/// One physical scalar piece of a by-value or by-register value.
#[derive(Clone, Debug)]
pub struct ValuePart {
    pub offset: usize,
    pub size: usize,
    pub ir_type: ir::Type,
}

/// How a source-level C value crosses a function boundary.
#[derive(Clone, Debug)]
pub enum ValuePlan {
    /// Ordinary scalar (or void when used as a result).
    Scalar,
    /// Aggregate passed/returned in one or more physical parts.
    Direct { size: usize, parts: Vec<ValuePart> },
    /// Aggregate passed by caller-allocated copy or returned through a hidden
    /// result pointer, according to the ABI.
    Indirect { size: usize },
    /// Aggregate passed by value in the caller's stack argument area.
    ///
    /// `padding` is the number of alignment bytes inserted by the ABI before
    /// this argument. It is materialized as one extra `StructArgument`
    /// parameter when non-zero, so callers and callees still see the exact
    /// System V stack layout.
    Stack {
        size: usize,
        align: usize,
        padding: usize,
    },
}

impl ValuePlan {
    pub fn aggregate_size(&self) -> Option<usize> {
        match self {
            Self::Scalar => None,
            Self::Direct { size, .. } | Self::Indirect { size } | Self::Stack { size, .. } => {
                Some(*size)
            }
        }
    }

    pub fn is_indirect(&self) -> bool {
        matches!(self, Self::Indirect { .. })
    }
}

/// A register/stack slot that a variadic definition must spill so that
/// `va_start` can reach unnamed arguments.
#[derive(Clone, Debug)]
pub struct VariadicSpill {
    /// Index into the low-level Cranelift function arguments.
    pub argument_index: usize,
    /// Byte displacement from the frame pointer (Windows x64) or from the
    /// start of the register-save area (System V x64).
    pub displacement: usize,
}

#[derive(Clone, Debug)]
pub enum VariadicProloguePlan {
    WindowsX64 {
        spills: Vec<VariadicSpill>,
        va_list_displacement: usize,
    },
    SystemVX64 {
        save_area_size: usize,
        save_area_align: usize,
        spills: Vec<VariadicSpill>,
        gpr_used: usize,
        fp_used: usize,
        overflow_arg_offset: usize,
    },
}

/// ABI-level signature plan for one function definition.
#[derive(Clone, Debug)]
pub struct SignaturePlan {
    pub signature: ir::Signature,
    pub parameters: Vec<ValuePlan>,
    pub result: ValuePlan,
    /// The result is an indirect result. In this plan its hidden pointer
    /// occupies the first physical argument slot.
    pub sret: bool,
    pub variadic: Option<VariadicProloguePlan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallArgumentKind {
    Normal,
    /// The argument occupies one variadic positional slot in a general-purpose
    /// register/stack slot and must be converted by the ABI.
    VariadicSlot,
}

#[derive(Clone, Debug)]
pub struct CallArgumentPlan {
    pub value: ValuePlan,
    pub kind: CallArgumentKind,
}

/// Extra call arguments appended after the source arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HiddenArgument {
    /// MSVC's x64 setjmp intrinsic takes the caller's pre-call RSP.
    StackPointer,
}

/// ABI-level plan for one call site.
#[derive(Clone, Debug)]
pub struct CallPlan {
    pub signature: ir::Signature,
    pub arguments: Vec<CallArgumentPlan>,
    pub result: ValuePlan,
    /// The hidden result pointer is the first physical argument.
    pub sret: bool,
    /// ABI-required arguments appended after the source arguments.
    pub hidden_arguments: Vec<HiddenArgument>,
    pub variadic_call: Option<VariadicCallPlan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariadicCallPlan {
    /// System V uses `%al` for the number of vector registers consumed.
    SystemV { vector_registers: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaClass {
    Integer,
    Sse,
}

#[derive(Clone, Debug)]
pub struct VaArgPart {
    pub offset: usize,
    pub size: usize,
    pub class: VaClass,
}

#[derive(Clone, Debug)]
pub enum VaArgPlan {
    /// One fixed-size slot containing the value, or a pointer to a copied
    /// aggregate when `indirect` is true.
    Slot { slot_size: usize, indirect: bool },
    /// System V `__va_list_tag` state with GP/FP register-save offsets and
    /// overflow-area fallback.
    SystemV {
        size: usize,
        align: usize,
        parts: Vec<VaArgPart>,
        memory: bool,
    },
}

pub trait Abi: Sync {
    fn default_call_conv(&self) -> CallConv;

    /// Whether this ABI requires a real frame pointer for its unwind and
    /// setjmp contract.
    fn frame_pointer_required(&self) -> bool;

    fn scalar_type(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        ty: TypeId,
    ) -> Result<ir::Type, String>;

    fn function_plan(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        function: &FunctionType,
        definition: bool,
    ) -> Result<SignaturePlan, String>;

    fn call_plan(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        function: &FunctionType,
        argument_types: &[TypeId],
        direct_name: Option<&str>,
    ) -> Result<CallPlan, String>;

    fn convert_variadic_scalar(
        &self,
        builder: &mut FunctionBuilder<'_>,
        types: &TypeTable,
        value: Value,
        ty: TypeId,
    ) -> Result<Value, String>;

    /// Initialize the pointer-represented va_list object at `destination`
    /// from the variadic frame described by `variadic`.
    fn initialize_va_list(
        &self,
        builder: &mut FunctionBuilder<'_>,
        types: &TypeTable,
        variadic: &VariadicProloguePlan,
        pointer_ty: ir::Type,
        destination: Value,
        save_area: Option<Value>,
    ) -> Result<(), String>;

    /// Copy the complete va_list state between two va_list objects.
    fn copy_va_list(
        &self,
        builder: &mut FunctionBuilder<'_>,
        types: &TypeTable,
        pointer_ty: ir::Type,
        destination: Value,
        source: Value,
    ) -> Result<(), String>;

    /// Describe how `va_arg(ap, ty)` reads and advances the va_list state.
    fn va_arg_plan(&self, types: &TypeTable, ty: TypeId) -> Result<VaArgPlan, String>;

    /// Whether calls need Cranelift's reserved scratch register (R15 on x64)
    /// for ABI-mandated variadic trampolines.
    fn pinned_register_required(&self) -> bool {
        false
    }
}

pub fn lookup(kind: AbiKind) -> Result<&'static dyn Abi, String> {
    match kind {
        AbiKind::WindowsX64 => Ok(&windows_x64::WINDOWS_X64),
        AbiKind::SystemVX64 => Ok(&systemv_x64::SYSTEMV_X64),
        AbiKind::AppleAArch64 => Err("Apple AArch64 ABI is not implemented yet".into()),
    }
}

pub(super) fn integer_type_of_size(size: usize) -> Result<ir::Type, String> {
    Ok(match size {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        8 => types::I64,
        _ => return Err(format!("no integer ABI type of size {size}")),
    })
}
