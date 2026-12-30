//! Target-independent HIR optimizations.

mod inline;

use crate::ir::Program;

/// Prefix used for the synthetic labels that terminate inlined regions.
pub(crate) const INLINE_END_LABEL_PREFIX: &str = "__rcc_inline_end_";

/// Run the optimization passes that are independent of the selected target.
pub fn optimize(program: &mut Program) -> Result<usize, String> {
    inline::inline_functions(program)
}
