//! Answers for the `__has_*` operators in `#if` expressions.
//!
//! The answers describe what rcc itself supports, not what an installed GCC
//! would support. A query naming a builtin or attribute that lowering does not
//! implement stays false, so headers take their portable fallback path.

use cpp_toolchain::FeatureProbe;

/// Builtins that `src/lower/expr.rs` knows how to lower.
const BUILTINS: &[&str] = &[
    "__builtin_expect",
    "__builtin_fpclassify",
    "__builtin_huge_val",
    "__builtin_huge_valf",
    "__builtin_huge_vall",
    "__builtin_inf",
    "__builtin_inff",
    "__builtin_infl",
    "__builtin_nan",
    "__builtin_nanf",
    "__builtin_nanl",
    "__builtin_offsetof",
    "__builtin_va_arg",
    "__builtin_va_copy",
    "__builtin_va_end",
    "__builtin_va_start",
];

/// Declaration attributes that are harmless to accept and ignore. Attributes
/// that change layout or code generation are deliberately not advertised.
const ATTRIBUTES: &[&str] = &[
    "__cdecl",
    "__stdcall",
    "__fastcall",
    "__thiscall",
    "__vectorcall",
    "cold",
    "deprecated",
    "dllimport",
    "dllexport",
    "format",
    "hot",
    "malloc",
    "maybe_unused",
    "noinline",
    "nonnull",
    "noreturn",
    "nothrow",
    "pure",
    "unused",
    "used",
    "warn_unused_result",
];

#[derive(Default)]
pub struct GccFeatures;

/// Operators GCC exposes to `defined(...)` and `#ifdef` without being ordinary
/// macros. rcc makes the same names visible from `EvalMacros::lookup`.
pub(super) fn is_query_operator(name: &str) -> bool {
    matches!(
        name,
        "__has_include"
            | "__has_include_next"
            | "__has_builtin"
            | "__has_attribute"
            | "__has_feature"
            | "__has_extension"
            | "__has_c_attribute"
            | "__has_cpp_attribute"
    )
}

impl FeatureProbe for GccFeatures {
    fn answer(&self, operator: &str, operand: &str) -> Option<i128> {
        match operator {
            "__has_builtin" => Some(i128::from(BUILTINS.contains(&operand))),
            "__has_attribute" => Some(i128::from(ATTRIBUTES.contains(&operand))),
            // rcc does not implement C++ or C23 attributes, Clang features,
            // extensions or declspec attributes. GCC 15's C front end answers
            // these standard attribute queries too; zero is the portable path.
            "__has_feature"
            | "__has_extension"
            | "__has_c_attribute"
            | "__has_cpp_attribute"
            | "__has_declspec_attribute" => Some(0),
            _ => None,
        }
    }
}
