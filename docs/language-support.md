# Language support

rcc implements a subset of C sufficient for real programs such as cJSON. The
sections below describe the supported surface and the cases that currently fail
or behave differently from GCC and Clang.

## Types and declarations

- `void`, `_Bool`, `char`, `signed char`, `unsigned char`, `short`, `int`,
  `long`, `long long`, `float`, `double`, pointers, arrays, structs, unions,
  enums, typedefs, and function pointers.
- `long` follows the target data model: 32 bits on Windows x64 and 64 bits on
  Linux x64.
- Global variables, including function-pointer, string, and aggregate
  initializers with relocations.
- `extern`, `static`, block-scope `static` and `extern`, local variable
  declarations, and aggregate/array initialization with strings and common
  designated initializers.

## Expressions

- Integer, floating-point, character, and string literals.
- Arithmetic, bitwise, comparison, and logical operators, including
  short-circuit `&&` and `||`.
- Conditional and comma expressions, assignment and compound assignment,
  prefix and postfix `++`/`--`.
- `sizeof` and `_Alignof`.
- Explicit and implicit numeric conversions, pointer arithmetic and
  subscripting, and `.`/`->` member access.

## Statements

Blocks, `if`/`else`, `while`, `do`/`while`, `for`, `switch`/`case`/`default`
with fallthrough, `break`, `continue`, `goto` and labels, declarations, and
`return`.

## Functions and calling conventions

- Ordinary and recursive functions, indirect calls, function pointers, and
  computed goto.
- Windows x64: passing and returning structs and unions by value, variadic
  function definitions, variadic UCRT calls such as `printf` and `sprintf`, and
  GCC-style `__builtin_va_*` operations.
- Linux x64: System V INTEGER/SSE aggregate classification, all-or-nothing
  register allocation, stack copying of large aggregates, `sret`,
  variadic `%al` setup, `__va_list_tag` register-save and overflow areas,
  `__builtin_va_*`, and `.eh_frame` generation.

ABI details for both targets are in [Platforms](platforms.md).

## Builtins and declaration extensions

The lowering layer implements:

- `__builtin_expect`;
- `__builtin_fpclassify`;
- `__builtin_nan`, `__builtin_nanf`, `__builtin_nanl`;
- `__builtin_inf`, `__builtin_inff`, `__builtin_infl`;
- `__builtin_huge_val`, `__builtin_huge_valf`, `__builtin_huge_vall`;
- `__builtin_offsetof`;
- `__builtin_va_start`, `__builtin_va_arg`, `__builtin_va_end`, and
  `__builtin_va_copy`.

`__has_builtin` reports true only for the builtins rcc implements. Common
MSVC declaration decorations, including `__declspec(...)`, `__cdecl`,
`__stdcall`, and related x64 calling-convention spellings, are accepted; the
64-bit calling-convention spellings are equivalent on x64.

## Type qualifiers

`const`, `volatile`, and `restrict` are part of the type model and are
propagated through objects, pointers, members, and memory accesses.

- Assignments, compound assignments, and increments of read-only lvalues are
  rejected.
- `volatile` locals are not promoted to SSA values, and volatile scalar and
  aggregate accesses use volatile memory flags.
- `restrict` is represented in the type but does not currently drive
  alias-based optimization.
- C11 `_Atomic` is not implemented; atomic declarations produce an explicit
  error. rcc does not silently treat `_Atomic` as a non-atomic object.
- Full const-correctness diagnostics are not implemented.

## Limitations

The following limits apply to the current implementation:

- **System V `long double`:** x87 scalar code generation is not implemented.
  On Linux, function definitions, calls, and `va_arg` with scalar `long double`
  produce errors. Uncalled declarations can be imported with placeholder
  signatures. Aggregates containing `long double` are passed as MEMORY, but
  returning such an aggregate requires x87 `st0` and its definitions and calls
  are rejected. On Windows, `long double` is implemented as the 8-byte
  `double`.
- **Other types and members:** `_Float16`, `_Complex`, `__int128`, and
  bitfields are not supported. `_Float128` and `__float128` appear in Linux
  headers only as parse-time mappings to a placeholder type and cannot be
  evaluated reliably.
- **Language features:** variable-length arrays, wide strings, C11 `_Generic`,
  and thread-local storage are not supported.
- **Declarations and layout:** `_Alignas` alignment semantics are not applied,
  and `#pragma pack` is ignored; layout uses natural alignment. System-header
  `inline`/`__inline` function definitions are skipped, so calls to them may
  fail as undeclared or at link time.
- **Diagnostics:** rcc does not implement all C semantic diagnostics, including
  every undefined-behavior check or complete prototype-compatibility check. It
  reports the first parsing or type error with source file and line/column
  information.
- **Preprocessor and source locations:** `#line` does not affect diagnostic
  locations. `#include MACRO` supports only simple object-macro expansion.
- **Linux object model:** only non-PIE executables and static executables are
  supported. `-shared`, PIE, PIC code generation, and the PC-relative `.eh_frame`
  relocations required by shared libraries are not implemented. `-fPIC` is
  accepted but does not change code generation.
- **System V aggregate alignment:** stack-passed aggregates requiring more than
  16-byte alignment are not supported and produce an error.
- **Debug and assembly output:** `-g` is accepted but emits no DWARF or CodeView
  debug information. `-S` emits a platform disassembler listing, not
  reassemblable GCC-style assembly.
- **Targets:** only Windows x86-64 and Linux x86-64 are implemented. Apple
  AArch64 has target constants only; its ABI, platform layer, and unwind
  support are missing.
