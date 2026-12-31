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
    "__c11_atomic_init",
    "__c11_atomic_load",
    "__c11_atomic_store",
    "__c11_atomic_exchange",
    "__c11_atomic_compare_exchange_strong",
    "__c11_atomic_compare_exchange_weak",
    "__c11_atomic_thread_fence",
    "__c11_atomic_signal_fence",
    "__c11_atomic_fetch_add",
    "__c11_atomic_fetch_sub",
    "__c11_atomic_fetch_and",
    "__c11_atomic_fetch_or",
    "__c11_atomic_fetch_xor",
    "__atomic_load_n",
    "__atomic_load",
    "__atomic_store_n",
    "__atomic_store",
    "__atomic_exchange_n",
    "__atomic_exchange",
    "__atomic_compare_exchange_n",
    "__atomic_compare_exchange",
    "__atomic_thread_fence",
    "__atomic_signal_fence",
    "__atomic_is_lock_free",
    "__atomic_always_lock_free",
    "__atomic_test_and_set",
    "__atomic_clear",
    "__atomic_fetch_add",
    "__atomic_fetch_sub",
    "__atomic_fetch_and",
    "__atomic_fetch_or",
    "__atomic_fetch_xor",
    "__atomic_fetch_nand",
    "__sync_fetch_and_add",
    "__sync_fetch_and_sub",
    "__sync_fetch_and_and",
    "__sync_fetch_and_or",
    "__sync_fetch_and_xor",
    "__sync_fetch_and_nand",
    "__sync_bool_compare_and_swap",
    "__sync_val_compare_and_swap",
    "__sync_lock_test_and_set",
    "__sync_lock_release",
    "__sync_synchronize",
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
