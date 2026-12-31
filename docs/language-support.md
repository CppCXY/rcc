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
- Bit-fields with named, unnamed, and zero-width members. Consecutive
  bit-fields share a storage unit of their declared integer type, reads apply
  the bit mask and signedness of the field, and writes update the containing
  unit without disturbing neighboring fields.
- `#pragma pack` supports packing values 1, 2, 4, 8, and 16, `push`/`pop` with
  optional stack labels, and macro-expanded arguments. Packing caps natural
  member alignment; explicit `_Alignas` field alignment remains in effect.
- Automatic variable-length arrays with runtime bounds, runtime `sizeof`, and
  full subscript chains, including multidimensional arrays. Array parameters
  using the `int values[n]` spelling decay to pointers.
- Global variables, including function-pointer, string, and aggregate
  initializers with relocations.
- `extern`, `static`, block-scope `static` and `extern`, local variable
  declarations, `_Thread_local` objects, and aggregate/array initialization
  with strings, wide strings, and chained designated initializers.
- GNU `__auto_type` for file-scope and block-scope variable declarations with
  an initializer (the declarator must be a plain identifier), and
  `typeof`/`__typeof__` with either a type name or an expression.

## Expressions

- Integer, floating-point, character, narrow, wide, and Unicode string
  literals (`L`, `u`, `U`, and `u8`).
- Arithmetic, bitwise, comparison, and logical operators, including
  short-circuit `&&` and `||`.
- Conditional and comma expressions, assignment and compound assignment,
  prefix and postfix `++`/`--`.
- `sizeof` and `_Alignof`; `sizeof` accepts runtime-bound array type names such
  as `sizeof(int[n])`.
- Explicit and implicit numeric conversions, pointer arithmetic and
  subscripting, and `.`/`->` member access.
- C11 `_Generic` selection. The controlling expression is converted as an
  rvalue, the selected association is the only one evaluated, and duplicate
  compatible associations or multiple defaults are rejected.
- GNU statement expressions `({ ... })`, whose value is the final expression;
  declarations and nested scopes inside the expression are supported. The
  `__extension__` marker is accepted and ignored.

## Statements

Blocks, `if`/`else`, `while`, `do`/`while`, `for`, `switch`/`case`/`default`
with fallthrough, `break`, `continue`, `goto` and labels, declarations, and
`return`.

`_Static_assert` and the `static_assert` spelling are evaluated during
compilation; a false constant condition is reported together with the supplied
message.

## Functions and calling conventions

- Ordinary and recursive functions, indirect calls, function pointers, and
  computed goto.
- Function definitions whose declared return type is a pointer to a function.
- Windows x64: passing and returning structs and unions by value, variadic
  function definitions, variadic UCRT calls such as `printf` and `sprintf`, and
  GCC-style `__builtin_va_*` operations.
- Linux x64: System V INTEGER/SSE aggregate classification, all-or-nothing
  register allocation, stack copying of large aggregates, `sret`,
  variadic `%al` setup, `__va_list_tag` register-save and overflow areas,
  `__builtin_va_*`, and `.eh_frame` generation.
- `__builtin_va_arg` accepts complex type declarators, including function
  pointers, pointers to arrays, and record types, and the va-list operand can be
  any modifiable lvalue expression rather than only a plain identifier.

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
- `__func__`, `__FUNCTION__`, and `__PRETTY_FUNCTION__` as the current
  function name.

`__has_builtin` reports true only for the builtins rcc implements. Common
MSVC declaration decorations, including `__declspec(...)`, `__cdecl`,
`__stdcall`, and related x64 calling-convention spellings, are accepted; the
64-bit calling-convention spellings are equivalent on x64.

## Type qualifiers

`const`, `volatile`, `restrict`, and `_Atomic` are part of the type model and
are propagated through objects, pointers, members, and memory accesses.

- Assignments, compound assignments, and increments of read-only lvalues are
  rejected.
- `volatile` locals are not promoted to SSA values, and volatile scalar and
  aggregate accesses use volatile memory flags.
- `_Atomic` is accepted as a type specifier (`_Atomic int`, `_Atomic(int)`) or
  qualifier (`int * _Atomic`). Scalar atomic loads and stores use target atomic
  instructions. Atomic integer objects support the complete set of arithmetic,
  bitwise, and shift compound assignments, and atomic pointer objects support
  compound addition and subtraction. Atomic integer and pointer increments use
  native read-modify-write operations; multiplication, division, shifts, and the
  other operations use compare-exchange loops. Atomic `float` and `double`
  objects support arithmetic compound assignments and increment/decrement, and
  `_Atomic _Bool` supports increment/decrement and compound assignment. Atomic
  bit-fields and atomic `long double` are rejected with an explicit diagnostic.
  `_Atomic` record declarations are accepted only for the GCC `atomic_flag`
  representation (a single one-byte `__val` field); its flag builtins work, but
  direct member access, assignment, passing, returning, and copy-initializing
  atomic records by value are rejected. Atomic builtins used by the Windows
  C11 `stdatomic.h` wrappers are
  supported for `__c11_atomic_init`, load, store, exchange, weak/strong
  compare-exchange, and the fetch operations. The scalar GCC forms
  `__atomic_load_n`, `__atomic_store_n`, `__atomic_exchange_n`,
  `__atomic_compare_exchange_n`, `__atomic_fetch_*`, and the legacy
  `__sync_fetch_and_*` operations are supported. The generic GCC forms
  `__atomic_load`, `__atomic_store`, `__atomic_exchange`, and
  `__atomic_compare_exchange` take value and result pointers. Fences
  (`__atomic_thread_fence`, `__atomic_signal_fence`, `__c11_atomic_*_fence`),
  lock-free queries (`__atomic_is_lock_free`, `__atomic_always_lock_free`),
  `__atomic_test_and_set`/`__atomic_clear`, and the legacy
  `__sync_bool_compare_and_swap`, `__sync_val_compare_and_swap`,
  `__sync_lock_test_and_set`, `__sync_lock_release`, and `__sync_synchronize`
  operations are also supported. GCC's `stdatomic.h` wrapper macros work with
  the GNU statement-expression, `__auto_type`, and `typeof` support above.
  Memory-order arguments are validated, but every operation uses sequentially
  consistent access; a thread fence emits a full ordering barrier, a signal
  fence only a compiler barrier, and weak compare-exchange always uses strong
  semantics.
- `_Thread_local` objects use the target TLS model on Windows and Linux.
- `_Alignas` is applied to globals, automatic locals, and record fields. It
  accepts an integer constant expression or a type name, and supports
  alignments up to 16 bytes.
- `restrict` is represented in the type but does not currently drive
  alias-based optimization.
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
- **Other types:** `_Float16`, `_Complex`, and `__int128` are not supported.
  `_Float128` and `__float128` appear in Linux headers only as parse-time
  mappings to a placeholder type and cannot be evaluated reliably.
- **Variable-length arrays:** automatic VLAs are allocated with `malloc` and
  released on normal scope exit, `break`, `continue`, `goto`, and `return`.
  A `longjmp` that leaves the scope bypasses that cleanup. VLA typedefs,
  and using a row of a multidimensional VLA as a pointer (for example `a[i]`
  without the remaining subscripts) are not supported. Jumping into a VLA
  scope is not diagnosed.
- **Atomic and thread-local details:** atomic objects are limited to scalar
  integer, pointer, `float`, and `double` types; the `atomic_flag` record shape
  is the only accepted atomic record. General atomic aggregates, atomic
  bit-fields, atomic `long double`, and 16-byte atomic operations are not
  supported, so lock-free queries report true only for 1, 2, 4, and 8 bytes.
  The legacy `__sync_*_and_fetch` post-update operations are not implemented.
  Block-scope `_Thread_local` objects must also be `static` or `extern`.
- **String encodings:** adjacent string literals with different encodings are
  rejected. In C23 modes `u8` uses an unsigned 8-bit element type rather than a
  distinct `char8_t` type.
- **Declarations and layout:** `_Alignas` supports alignments up to 16 bytes and
  rejects weaker-than-natural alignments, VLAs, bit-fields, functions,
  typedefs, and parameters. System-header `inline`/`__inline` function definitions are
  skipped, so calls to them may fail as undeclared or at link time.
- **Diagnostics:** rcc does not implement all C semantic diagnostics, including
  every undefined-behavior check or complete prototype-compatibility check. It
  reports the first parsing or type error with source file and line/column
  information.
- **Preprocessor and source locations:** `#line` does not affect diagnostic
  locations. `#include MACRO` supports only simple object-macro expansion.
- **Linux object model:** non-PIE executables, PIE executables, shared objects,
  and static executables are supported. `-shared` and `-pie` enable PIC code
  generation automatically; `-fPIC`/`-fPIE` select it explicitly. Call and data
  references use PLT/GOT relocations, and `.eh_frame` uses PC-relative
  relocations against section symbols.
- **System V aggregate alignment:** stack-passed aggregates requiring more than
  16-byte alignment are not supported and produce an error.
- **Debug and assembly output:** `-g` is accepted but emits no DWARF or CodeView
  debug information. `-S` emits a platform disassembler listing, not
  reassemblable GCC-style assembly.
- **Targets:** only Windows x86-64 and Linux x86-64 are implemented. Apple
  AArch64 has target constants only; its ABI, platform layer, and unwind
  support are missing.
