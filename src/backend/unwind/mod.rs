//! Object-format-specific unwind metadata.
//!
//! Calling conventions and object formats are independent: System V x64 on
//! ELF and Windows x64 on COFF both use x64, but their unwind tables have
//! completely different encodings. The generic emitter only asks this layer
//! to record/emit the selected format.

mod windows_x64;

use cranelift_codegen::CompiledCode;
use cranelift_codegen::isa::TargetIsa;
use cranelift_module::FuncId;
use cranelift_object::ObjectProduct;

use crate::platform::TargetSpec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindPolicy {
    None,
    /// COFF `.pdata`/`.xdata` for Windows x64.
    WindowsX64,
}

impl UnwindPolicy {
    pub fn for_target(target: &TargetSpec) -> Result<Self, String> {
        match target.abi {
            crate::platform::AbiKind::WindowsX64 => Ok(Self::WindowsX64),
            crate::platform::AbiKind::SystemVX64 | crate::platform::AbiKind::AppleAArch64 => Err(
                format!("unwind policy for {} is not implemented yet", target.triple),
            ),
        }
    }

    pub fn enabled(self) -> bool {
        !matches!(self, Self::None)
    }
}

pub struct FunctionUnwind {
    pub(super) id: FuncId,
    pub(super) size: u32,
    pub(super) bytes: Vec<u8>,
}

pub fn function_unwind(
    policy: UnwindPolicy,
    isa: &dyn TargetIsa,
    id: FuncId,
    compiled: &CompiledCode,
) -> Result<Option<FunctionUnwind>, String> {
    match policy {
        UnwindPolicy::None => Ok(None),
        UnwindPolicy::WindowsX64 => windows_x64::function_unwind(isa, id, compiled).map(Some),
    }
}

pub fn emit(
    product: &mut ObjectProduct,
    policy: UnwindPolicy,
    functions: &[FunctionUnwind],
) -> Result<(), String> {
    match policy {
        UnwindPolicy::None => Ok(()),
        UnwindPolicy::WindowsX64 => windows_x64::emit(product, functions),
    }
}
