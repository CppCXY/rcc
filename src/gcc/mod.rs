//! GCC compatibility layer.
//!
//! rcc does not invoke a GCC compiler: it pretends to be one. This module is the
//! source of that identity. It creates the predefined macro environment that C
//! sources see, including the compiler identity (`__GNUC__` and friends), C
//! standard macros, the Windows x86-64 data model, integer type/limit macros and
//! the compiler query operators (`__has_builtin`, `__has_attribute`, ...).
//!
//! Header files are still real system headers. They are discovered through
//! `cpp_toolchain` (see `crate::toolchain`); nothing from GCC's resource directory
//! is bundled or read here.

mod features;
mod macros;

pub use features::{GccFeatures, is_query_operator};
pub use macros::predefined_macros;
