//! Simulated compiler environments.
//!
//! rcc does not invoke an external compiler. A [`CompilerEnvironment`]
//! describes the compiler identity that source code sees: its predefined
//! macros and the answers to its `__has_*` queries. GCC is implemented today;
//! another compiler can be added beside it without changing platform code.

mod gcc;

use cpp_toolchain::FeatureProbe;

use crate::platform::TargetSpec;

pub use gcc::GccEnvironment;

pub trait CompilerEnvironment {
    fn name(&self) -> &'static str;

    /// Compiler-predefined macros for the selected target and C standard.
    fn predefined_macros(&self, target: &TargetSpec, standard: &str) -> String;

    /// Whether the compiler exposes this operator to `defined`/`#ifdef`.
    fn is_query_operator(&self, name: &str) -> bool;

    /// Answers for `__has_builtin`, `__has_attribute`, etc.
    fn feature_probe(&self) -> &dyn FeatureProbe;
}

/// The compiler identity rcc presents by default. This can later grow a
/// selector (for example `--compiler-env=clang`) without changing callers.
pub fn current() -> Box<dyn CompilerEnvironment> {
    Box::new(GccEnvironment::default())
}
