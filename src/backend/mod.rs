//! Code-generation backends.
//!
//! The driver and the HIR are backend-neutral. A backend consumes the arena HIR
//! together with the frontend source map (for diagnostics) and returns a native
//! object file for the compiler's target ABI.

pub mod abi;
pub mod cranelift;
pub mod unwind;

pub use cranelift::CraneliftBackend;
pub use unwind::UnwindPolicy;

use crate::frontend::Frontend;
use crate::ir;
use crate::platform::AbiKind;

#[derive(Clone, Debug)]
pub struct Options {
    /// Cranelift spelling: `none`, `speed` or `speed_and_size`.
    pub opt_level: String,
    /// Target triple understood by Cranelift, selected by the platform layer.
    pub target: String,
    /// C ABI selected by the target description.
    pub abi: AbiKind,
    /// Unwind metadata format selected for the target object format.
    pub unwind: UnwindPolicy,
    /// Emit position-independent code using GOT-relative symbol addresses.
    pub pic: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            opt_level: "none".to_string(),
            target: String::new(),
            abi: AbiKind::WindowsX64,
            unwind: UnwindPolicy::None,
            pic: false,
        }
    }
}

pub trait Backend {
    fn name(&self) -> &'static str;

    fn emit_object(
        &self,
        frontend: &Frontend,
        program: &ir::Program,
        options: &Options,
    ) -> Result<Vec<u8>, String>;
}
