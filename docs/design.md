# Design

rcc is organized as a target-independent C front end and HIR with explicit
platform, ABI, and code-generation boundaries. The current implementation
targets Windows x86-64 (MSVC ABI) and Linux x86-64 (System V ABI).

## Compiler pipeline

```text
C sources
  -> preprocessing
  -> parsing
  -> semantic checks and CST-to-HIR lowering
  -> arena HIR
  -> ABI planning and Cranelift code generation
  -> object file
  -> platform linker
```

The driver selects the stage from the output mode. `-E` stops after
preprocessing, `-fsyntax-only` performs parsing and type checking without
writing an output file, `-c` produces an object file, and linking invokes the
platform linker on generated and supplied object files. `-S` disassembles a
generated object file rather than writing reassemblable assembly.

## Source layout

```text
src/
  compiler_env/   compiler identity, GCC macros, and __has_* queries
  platform/       Platform trait, target descriptions, Windows and Linux support
  frontend/       preprocessing integration and parsing
  lower/          semantic checks and direct CST-to-HIR lowering
  ir/             arena HIR and interned type table
  opt/            target-independent HIR optimizations (inlining)
  backend/        Backend trait, ABI plans, Cranelift backend, unwind encoders
  driver/         command-line parsing and compilation orchestration
```

### Compiler environment

`CompilerEnvironment` abstracts the compiler identity presented to headers. The
current implementation is `GccEnvironment`. It defines the GCC version macros,
C standard version, target architecture and data-model macros, and integer and
floating-point limit macros used by headers such as `<limits.h>` and
`<float.h>`. `GccFeatures` answers queries such as `__has_builtin` and
`__has_attribute`; it reports support only for the subset rcc implements.

Target facts such as data model, char signedness, and `long double` format come
from `TargetSpec`. Adding another identity, such as a Clang or MSVC environment,
would be done by implementing `CompilerEnvironment`; rcc currently provides only
the GCC-compatible environment.

### Platform layer

The `Platform` trait owns differences between operating systems:

- target description and compatibility macros for system headers;
- system include paths;
- linking and disassembly;
- default object extension and executable name.

The driver and front end use this abstraction instead of Windows- or
Linux-specific APIs. Windows and Linux x64 are connected through
`platform::current`. Apple AArch64 has only target-description and data-model
constants; its ABI, platform implementation, and unwind support do not exist.

Platform discovery does not use a C compiler or a compiler link driver. On
Windows, `cpp_toolchain` provides MSVC and Windows SDK layout discovery, while
the platform layer selects the linker and disassembler directly. On Linux, rcc
scans standard directories for GCC/Clang builtin headers, multiarch headers,
startup objects, the dynamic loader, and libraries, then invokes GNU ld or lld
itself. Details are in [Platforms](platforms.md).

### Front end

The front end uses `cpp_toolchain`'s low-level preprocessing interface for
macros, conditional compilation, and token cooking. rcc implements recursive
`#include` expansion, the include stack, `#pragma once`, and the mapping from
preprocessed text offsets back to source files and line/column positions.

Parsing uses `cpp_parser` in its GNU C dialect. Operating-system and header
compatibility macros are supplied by the platform layer: Windows headers use
macros such as `_NO_CRT_STDIO_INLINE` and `__pragma(...)`, while Linux headers
receive macros such as `__linux__`, `__unix__`, and `__ELF__`.

### Lowering and HIR

Lowering performs semantic checks while walking the parsed concrete syntax tree
(CST). It lowers directly into the final arena form:

- types are interned in a `TypeTable` and referenced by `TypeId`;
- expressions are appended to `Program::exprs` and referenced by `ExprId`;
- statements are appended to `Program::stmts` and referenced by `StmtId`;
- locals and globals use arena indices and `TypeId` references.

Children are created before their parents and linked by index. There is no
separate recursive expression or statement tree that must afterwards be
flattened. CST traversal itself remains recursive, so the compiler runs on a
worker thread with a 128 MiB stack to handle deeply nested input.

Type interning includes qualifiers. `const`, `volatile`, `restrict`, and
`_Atomic` are carried on the type, propagated through pointers, members, and
accesses, and consulted during code generation. `volatile` and `_Atomic` locals
are not promoted to SSA values, and volatile accesses use volatile memory
flags. Atomic scalar loads and stores use Cranelift atomic memory operations;
integer and pointer read-modify-write updates use `atomic_rmw`.

Thread-local globals use the target TLS model (`coff` on Windows and `elf_gd`
on Linux). Variable-length arrays keep their runtime dimensions and total size
in hidden locals; automatic storage is allocated for the VLA local and released
by the existing lexical-scope cleanup paths used by `break`, `continue`, `goto`,
and `return`.

### Backend and ABI

`backend::Backend` consumes the HIR and source mapping and returns target object
file bytes. It does not expose Cranelift APIs to the driver, so another backend
can be added behind the same interface. The current implementation is
`CraneliftBackend`.

The target triple, ABI, and unwind policy are selected by the platform layer.
`backend/abi` turns a calling convention into argument and result plans. The
current plans cover Windows x64 and System V x64. `backend/unwind` implements
Windows x64 `.pdata`/`.xdata` unwind information; Linux uses the `.eh_frame`
generated by `cranelift-object` and retains frame pointers by default.

The Cranelift backend is split under `src/backend/cranelift/` by responsibility:
entry and object generation, function setup, analysis, emitter state,
statements, expressions, memory access, scalar operations, calls, variadics,
and tests.

### Driver

The driver parses the GCC-style command line and orchestrates compilation. It
supports multiple sources in one invocation, preprocessing-only, compile-only,
syntax-only, object and dependency output, and linking supplied objects and
libraries with newly compiled sources.

## Optimization layering

Optimization is split between target-independent HIR passes and Cranelift. The
driver runs the HIR optimizer after lowering when optimization is enabled;
`-O0` skips it. Cranelift then provides general SSA construction, optimization,
instruction selection, and register allocation.

`src/opt/` currently contains an inliner for small direct calls within one
translation unit. Candidate functions must have scalar parameters and result,
must be non-variadic, and must not use switches, labels, computed goto,
varargs, or setjmp. Their bodies must be small and have modest automatic
storage. The candidate's own body is not rewritten, so inlining is one level
deep and recursive calls stay out-of-line. Each inlined call gets a result
local and remapped automatic locals; returns become an assignment to the result
followed by a jump to a synthetic end label, while static locals keep their
static storage. Calls are only hoisted from expression positions that are
guaranteed to execute, so short-circuit and conditional evaluation order is
preserved.

Current rcc-side optimizations include:

- direct calls to known non-variadic functions, with PC-relative relocations for
  imported functions;
- dense `switch` lowering to `br_table`;
- promotion of non-address-taken scalar locals to SSA values and registers;
- branch-oriented lowering of conditions, short-circuit operators, and
  conditional expressions, with constant conditions folded at the branch;
- lexical-scope lifetime cleanup and depth-based local cleanup at direct and
  computed gotos, plus removal of dead SSA block parameters after SSA building;
- non-negative integer bounds derived from constant evaluation and bounded
  local writes, used to zero-extend provably non-negative indexes, widening
  casts, and switch values;
- native extending loads for widening casts of narrow memory lvalues, and
  arithmetic shifts for pointer differences with power-of-two element sizes;
- a shared dispatcher for computed goto, with direct-index dispatch for
  read-only static tables of label addresses and hoisting of pure dispatch
  index expressions into that dispatcher.

Because computed-goto interpreter loops keep many local stack addresses live,
rcc disables Cranelift LICM for a translation unit that contains computed goto.
This avoids hoisting those stack-address calculations to the loop preheader,
where they would increase register pressure more than LICM saves.

## Compatibility model and differences

rcc uses GCC conventions as its external compatibility interface, not as an
implementation strategy.

- **Command line and macros:** rcc accepts common GCC option spellings and
  predefines `__GNUC__`, version, language, target, and limit macros. Its
  `__has_*` operators report only builtins and attributes that rcc implements.
- **Preprocessing and parsing:** the macro engine and GNU C parser come from
  `cpp_parser` and `cpp_toolchain`, but include resolution, source mapping,
  semantic analysis, lowering, and code generation are part of rcc. Neither
  package invokes GCC or Clang as a compiler.
- **Headers and libraries:** rcc does not bundle a C library or system headers.
  It discovers headers and libraries installed with Visual Studio/Windows SDK
  on Windows, and with libc, Linux UAPI headers, GCC/Clang builtin headers,
  binutils/lld, and the GCC runtime libraries on Linux. It uses platform macros
  and built-in attributes to parse these headers without compiling their
  compiler-specific inline wrappers.
- **Linking:** rcc builds linker arguments itself and invokes `link.exe` or
  `lld-link.exe` on Windows, and `ld` or an lld/GNU ld variant on Linux. It does
  not invoke `gcc`, `clang`, or another compiler as a link driver.
- **Code generation:** executable code is generated by Cranelift through rcc's
  ABI and unwind layers, not by GCC's RTL pipeline or by LLVM IR produced by
  Clang. Code generation and optimization behavior therefore differ from both
  toolchains.
- **Compatibility scope:** only the C language features, builtins, driver
  options, and targets documented in this repository are supported. Some
  compatibility switches are accepted without changing code generation;
  unsupported language features and platform features are listed in
  [Language support](language-support.md) and [Platforms](platforms.md).

These choices make rcc an independent compiler rather than a wrapper around an
existing toolchain. The cost is an intentionally smaller language and platform
surface than GCC or Clang.
