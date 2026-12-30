//! Code-generation backends.
//!
//! The driver and the HIR are backend-neutral. A backend consumes the arena HIR
//! together with the frontend source map (for diagnostics) and returns a native
//! object file for the compiler's target ABI.

pub mod cranelift;

pub use cranelift::CraneliftBackend;

use crate::frontend::Frontend;
use crate::ir;

#[derive(Clone, Debug)]
pub struct Options {
    /// Cranelift spelling: `none`, `speed` or `speed_and_size`.
    pub opt_level: String,
    /// Target triple understood by Cranelift, selected by the platform layer.
    pub target: String,
    /// Whether to emit the Windows x64 `.pdata`/`.xdata` unwind tables and use
    /// the Windows x64 variadic calling convention.
    pub windows_unwind: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            opt_level: "none".to_string(),
            target: String::new(),
            windows_unwind: false,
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
