//! The simulated GCC predefined macro environment for Windows x86-64.
//!
//! The values are deliberately written here rather than obtained from a host
//! compiler. They describe the target rcc emits code for: Windows x86-64, LLP64,
//! a 64-bit pointer and `long long` data model, and GCC 15.1 language identity.

use std::fmt::Write as _;

/// The GCC version rcc presents to source code. Keep the three components in
/// sync with the `__GNUC__` family below.
const GCC_VERSION: &str = "15.1.0";

/// Macros that do not depend on the selected C standard.
const FIXED: &[(&str, &str)] = &[
    // C environment.
    ("__STDC__", "1"),
    ("__STDC_HOSTED__", "1"),
    ("__STDC_UTF_16__", "1"),
    ("__STDC_UTF_32__", "1"),
    // Compiler identity.
    ("__GNUC__", "15"),
    ("__GNUC_MINOR__", "1"),
    ("__GNUC_PATCHLEVEL__", "0"),
    ("__GNUC_STDC_INLINE__", "1"),
    ("__GNUC_EXECUTION_CHARSET_NAME", "\"UTF-8\""),
    ("__GNUC_WIDE_EXECUTION_CHARSET_NAME", "\"UTF-16LE\""),
    ("__STRICT_ANSI__", "1"),
    ("__NO_INLINE__", "1"),
    // Windows on x86-64. There is intentionally no `_MSC_VER`: this is a GCC
    // environment, not an MSVC emulation.
    ("_WIN32", "1"),
    ("_WIN64", "1"),
    ("WIN32", "1"),
    ("__WIN32", "1"),
    ("__WIN32__", "1"),
    ("__WIN64", "1"),
    ("__WIN64__", "1"),
    ("__WINNT", "1"),
    ("__WINNT__", "1"),
    // Windows SDK/UCRT headers key some architecture-specific declarations on
    // these MSVC spellings even when they are preprocessed by a GNU compiler.
    ("_M_X64", "100"),
    ("_M_AMD64", "100"),
    ("__x86_64", "1"),
    ("__x86_64__", "1"),
    ("__amd64", "1"),
    ("__amd64__", "1"),
    ("__MMX__", "1"),
    ("__SSE__", "1"),
    ("__SSE2__", "1"),
    ("__SSE_MATH__", "1"),
    ("__SSE2_MATH__", "1"),
    // Byte order and bit sizes.
    ("__CHAR_BIT__", "8"),
    ("__ORDER_LITTLE_ENDIAN__", "1234"),
    ("__ORDER_BIG_ENDIAN__", "4321"),
    ("__ORDER_PDP_ENDIAN__", "3412"),
    ("__BYTE_ORDER__", "__ORDER_LITTLE_ENDIAN__"),
    ("__SIZEOF_SHORT__", "2"),
    ("__SIZEOF_INT__", "4"),
    ("__SIZEOF_LONG__", "4"),
    ("__SIZEOF_LONG_LONG__", "8"),
    ("__SIZEOF_POINTER__", "8"),
    ("__SIZEOF_FLOAT__", "4"),
    ("__SIZEOF_DOUBLE__", "8"),
    // rcc currently lowers `long double` as a double.
    ("__SIZEOF_LONG_DOUBLE__", "8"),
    ("__SIZEOF_SIZE_T__", "8"),
    ("__SIZEOF_PTRDIFF_T__", "8"),
    ("__SIZEOF_WCHAR_T__", "2"),
    ("__SIZEOF_WINT_T__", "2"),
    // Fundamental types used by system headers to define their typedefs.
    ("__SIZE_TYPE__", "long long unsigned int"),
    ("__PTRDIFF_TYPE__", "long long int"),
    ("__WCHAR_TYPE__", "short unsigned int"),
    ("__WINT_TYPE__", "short unsigned int"),
    ("__INTMAX_TYPE__", "long long int"),
    ("__UINTMAX_TYPE__", "long long unsigned int"),
    ("__INTPTR_TYPE__", "long long int"),
    ("__UINTPTR_TYPE__", "long long unsigned int"),
    ("__SIG_ATOMIC_TYPE__", "int"),
    ("__INT8_TYPE__", "signed char"),
    ("__UINT8_TYPE__", "unsigned char"),
    ("__INT16_TYPE__", "short int"),
    ("__UINT16_TYPE__", "short unsigned int"),
    ("__INT32_TYPE__", "int"),
    ("__UINT32_TYPE__", "unsigned int"),
    ("__INT64_TYPE__", "long long int"),
    ("__UINT64_TYPE__", "long long unsigned int"),
    ("__INT_LEAST8_TYPE__", "signed char"),
    ("__UINT_LEAST8_TYPE__", "unsigned char"),
    ("__INT_LEAST16_TYPE__", "short int"),
    ("__UINT_LEAST16_TYPE__", "short unsigned int"),
    ("__INT_LEAST32_TYPE__", "int"),
    ("__UINT_LEAST32_TYPE__", "unsigned int"),
    ("__INT_LEAST64_TYPE__", "long long int"),
    ("__UINT_LEAST64_TYPE__", "long long unsigned int"),
    ("__INT_FAST8_TYPE__", "signed char"),
    ("__UINT_FAST8_TYPE__", "unsigned char"),
    ("__INT_FAST16_TYPE__", "short int"),
    ("__UINT_FAST16_TYPE__", "short unsigned int"),
    ("__INT_FAST32_TYPE__", "int"),
    ("__UINT_FAST32_TYPE__", "unsigned int"),
    ("__INT_FAST64_TYPE__", "long long int"),
    ("__UINT_FAST64_TYPE__", "long long unsigned int"),
    // Limits and widths. Values are expressions so they can be used in `#if`.
    ("__SCHAR_MAX__", "0x7f"),
    ("__SHRT_MAX__", "0x7fff"),
    ("__INT_MAX__", "0x7fffffff"),
    ("__LONG_MAX__", "0x7fffffffL"),
    ("__LONG_LONG_MAX__", "0x7fffffffffffffffLL"),
    ("__WCHAR_MAX__", "0xffff"),
    ("__WCHAR_MIN__", "0"),
    ("__WINT_MAX__", "0xffff"),
    ("__WINT_MIN__", "0"),
    ("__SIG_ATOMIC_MAX__", "0x7fffffff"),
    ("__SIG_ATOMIC_MIN__", "(-__SIG_ATOMIC_MAX__ - 1)"),
    ("__SIZE_MAX__", "0xffffffffffffffffULL"),
    ("__PTRDIFF_MAX__", "0x7fffffffffffffffLL"),
    ("__INTMAX_MAX__", "0x7fffffffffffffffLL"),
    ("__UINTMAX_MAX__", "0xffffffffffffffffULL"),
    ("__INTPTR_MAX__", "0x7fffffffffffffffLL"),
    ("__UINTPTR_MAX__", "0xffffffffffffffffULL"),
    ("__INT8_MAX__", "0x7f"),
    ("__UINT8_MAX__", "0xff"),
    ("__INT16_MAX__", "0x7fff"),
    ("__UINT16_MAX__", "0xffff"),
    ("__INT32_MAX__", "0x7fffffff"),
    ("__UINT32_MAX__", "0xffffffffU"),
    ("__INT64_MAX__", "0x7fffffffffffffffLL"),
    ("__UINT64_MAX__", "0xffffffffffffffffULL"),
    ("__INT_LEAST8_MAX__", "0x7f"),
    ("__UINT_LEAST8_MAX__", "0xff"),
    ("__INT_LEAST16_MAX__", "0x7fff"),
    ("__UINT_LEAST16_MAX__", "0xffff"),
    ("__INT_LEAST32_MAX__", "0x7fffffff"),
    ("__UINT_LEAST32_MAX__", "0xffffffffU"),
    ("__INT_LEAST64_MAX__", "0x7fffffffffffffffLL"),
    ("__UINT_LEAST64_MAX__", "0xffffffffffffffffULL"),
    ("__INT_FAST8_MAX__", "0x7f"),
    ("__UINT_FAST8_MAX__", "0xff"),
    ("__INT_FAST16_MAX__", "0x7fff"),
    ("__UINT_FAST16_MAX__", "0xffff"),
    ("__INT_FAST32_MAX__", "0x7fffffff"),
    ("__UINT_FAST32_MAX__", "0xffffffffU"),
    ("__INT_FAST64_MAX__", "0x7fffffffffffffffLL"),
    ("__UINT_FAST64_MAX__", "0xffffffffffffffffULL"),
    ("__SCHAR_WIDTH__", "8"),
    ("__SHRT_WIDTH__", "16"),
    ("__INT_WIDTH__", "32"),
    ("__LONG_WIDTH__", "32"),
    ("__LONG_LONG_WIDTH__", "64"),
    ("__PTRDIFF_WIDTH__", "64"),
    ("__SIZE_WIDTH__", "64"),
    ("__WCHAR_WIDTH__", "16"),
    ("__WINT_WIDTH__", "16"),
    ("__INT_LEAST8_WIDTH__", "8"),
    ("__INT_LEAST16_WIDTH__", "16"),
    ("__INT_LEAST32_WIDTH__", "32"),
    ("__INT_LEAST64_WIDTH__", "64"),
    ("__INT_FAST8_WIDTH__", "8"),
    ("__INT_FAST16_WIDTH__", "16"),
    ("__INT_FAST32_WIDTH__", "32"),
    ("__INT_FAST64_WIDTH__", "64"),
    ("__SIG_ATOMIC_WIDTH__", "32"),
];

pub fn predefined_macros(standard: &str) -> String {
    let mut output = String::with_capacity(4096);
    output.push_str("/* rcc: simulated GCC 15.1.0 predefined macros for Windows x86-64 */\n");
    let _ = writeln!(output, "#define __VERSION__ \"{GCC_VERSION}\"");
    if let Some(version) = standard_version(standard) {
        let _ = writeln!(output, "#define __STDC_VERSION__ {version}");
    }
    for (name, value) in FIXED {
        let _ = writeln!(output, "#define {name} {value}");
    }

    // The `__has_*` names are compiler operators, not object-like macros. They
    // are deliberately absent from this table: the frontend makes them visible
    // to `defined` and `#ifdef` and answers them from `GccFeatures`, while macro
    // expansion leaves them intact for the condition parser to recognise.

    // rcc does not implement GCC's variadic builtins, but Windows x86-64 uses
    // a char-pointer va_list. A header that spells the type directly should
    // still see a usable type rather than an unknown name.
    let _ = writeln!(output, "#define __builtin_va_list char *");
    let _ = writeln!(output, "#define __builtin_ms_va_list char *");
    let _ = writeln!(output, "#define __builtin_sysv_va_list char *");
    output
}

fn standard_version(standard: &str) -> Option<&'static str> {
    match standard {
        "c99" => Some("199901L"),
        "c11" => Some("201112L"),
        "c17" => Some("201710L"),
        "c23" => Some("202311L"),
        // C89/C90 predates __STDC_VERSION__.
        _ => None,
    }
}
