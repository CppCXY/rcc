//! GCC compiler-environment simulation.
//!
//! This module supplies the compiler identity source code sees: `__GNUC__`,
//! C-standard macros, GCC's target/data-model macro spellings and the answers
//! to `__has_*` queries. The target's OS and ABI facts come from
//! [`crate::platform::TargetSpec`]; platform-specific header compatibility
//! macros come from the platform itself. No GCC executable or GCC header is
//! consulted.

mod features;
mod macros;

use cpp_toolchain::FeatureProbe;

use crate::compiler_env::CompilerEnvironment;
use crate::platform::TargetSpec;

use self::features::GccFeatures;

#[derive(Default)]
pub struct GccEnvironment {
    features: GccFeatures,
}

impl CompilerEnvironment for GccEnvironment {
    fn name(&self) -> &'static str {
        "gcc"
    }

    fn predefined_macros(&self, target: &TargetSpec, standard: &str) -> String {
        macros::predefined_macros(target, standard)
    }

    fn is_query_operator(&self, name: &str) -> bool {
        features::is_query_operator(name)
    }

    fn feature_probe(&self) -> &dyn FeatureProbe {
        &self.features
    }
}
