# ARM64 support plan

> **Status: deferred.** This is a design and implementation plan, not an active
> work item. Do not start it until the current C semantics work is complete and
> the maintainer explicitly starts the ARM64 milestone.

## Scope

Add AArch64 as a compilation target, starting with Linux AArch64
(`aarch64-unknown-linux-gnu`) and the AAPCS64 ABI. The primary development
workflow is cross-compilation from an x86-64 Linux host: rcc emits AArch64 ELF
objects, an AArch64 sysroot and linker produce executables, and QEMU user-mode
runs the generated programs for testing.

The first delivery is deliberately limited to:

- Linux AArch64 as a target, cross-compiled from an x86-64 host;
- ELF objects and executables using the System V AArch64 ABI;
- the C language, matching the existing x86-64 feature level.

Out of scope for the first delivery:

- running rcc natively on an AArch64 host;
- Windows ARM64 (PE/COFF, Windows ARM64 ABI and unwind, MSVC ARM64 libraries);
- macOS ARM64 (Mach-O, Apple AArch64 ABI, SDK);
- NEON/SIMD intrinsics, inline assembly, debug information, and C++.

Native AArch64 host support can reuse most of the target, ABI, and unwind work
later. Windows ARM64 and macOS ARM64 have different ABIs and object formats and
should be separate plans.

## Current foundations

The tree already contains:

- `Architecture::AArch64`, partial AArch64 predefined macros, and
  `TargetSpec::MACOS_ARM64` used by macro and data-model tests;
- a Cranelift AArch64 backend and the `SystemV`, `AppleAarch64`, and
  `WindowsFastcall` call conventions;
- architecture-neutral preprocessing, parsing, HIR lowering, and a type table
  driven by `TargetSpec` rather than x86-64 sizes;
- Linux object-generation and compile-only fixture tests that run on a
  non-Linux host when a sysroot is supplied.

`TargetSpec::MACOS_ARM64` is not a base for Linux AArch64: it uses the Apple
data model (notably an 8-byte `long double`) and has no platform, ABI, or
unwind implementation. Linux AArch64 needs its own `TargetSpec` with the LP64
layout and a 16-byte IEEE quad-precision `long double`.

## Gaps to close

- `platform::current()` only selects Windows x86-64 or Linux x86-64 hosts, and
  the driver rejects a `--target=` spelling other than the host target.
- `backend/abi` implements only Windows x64 and System V x64. The existing
  `AbiKind::AppleAArch64` lookup deliberately returns "not implemented yet".
- `backend/unwind` has only Windows x64 and System V x64 policies. The System V
  metadata path hardcodes x86-64 DWARF registers and PC-relative relocations.
- Linux include, library, GCC-install, startup-object, and dynamic-loader
  discovery hardcode x86-64 multiarch paths and the x86-64 loader.
- `cranelift-codegen` defaults to the host architecture. Cross-compiling from
  x86-64 requires enabling its `arm64` feature.
- `LongDoubleFormat` has only `Double` and `X87Extended`; Linux AArch64 needs an
  IEEE quad-precision representation.
- Host and target are coupled in the `Platform` implementation. A target
  selection layer is needed before `--target=aarch64-unknown-linux-gnu` can
  select AArch64 headers, ABI, linker, and backend together.

## Design direction

### Host and target selection

Separate the host toolchain environment from the selected compilation target.
The host still supplies the running rcc process and discovers executable
toolchains; the target supplies the triple, data model, ABI, unwind policy,
headers, startup objects, loader path, and linker selection.

Keep the current host target as the default. A proposed initial spelling is
`--target=aarch64-unknown-linux-gnu`; final spelling and accepted aliases are an
implementation decision. Cross-compilation must use the AArch64 sysroot and an
AArch64 linker explicitly and must never silently fall back to the host's x86-64
objects or linker.

### AArch64 ABI

Add a Linux AArch64 `AbiKind` and an AAPCS64 implementation behind the existing
`Abi` interface. It must cover:

- integer and pointer arguments in `x0`-`x7` and floating-point/SIMD arguments
  in `v0`-`v7`;
- aggregate classification, including homogeneous floating-point aggregates
  (HFA) and homogeneous vector aggregates (HVA);
- stack argument layout and 16-byte stack alignment;
- the indirect result pointer in `x8`;
- variadic calls, variadic definitions, and the AAPCS64 `va_list` layout;
- `_Thread_local`, atomics, `setjmp`/`longjmp`, function pointers, and the
  existing C runtime-helper paths.

Keep the x64 ABI modules intact. Apple AArch64 remains a separate ABI if macOS
support is added later; it must not be reused as the Linux AArch64 ABI.

### Unwind

Add an AArch64 ELF unwind policy that emits `.eh_frame` using AArch64 DWARF
register numbers and AArch64 relocations. Do not extend the x86-64 unwind
writer by special-casing AArch64. Windows ARM64 PE unwind and Apple compact
unwind are later, separate work.

### Linux cross toolchain

Make Linux discovery target-aware:

- locate `aarch64-linux-gnu` multiarch include/library directories, or a
  self-contained sysroot selected through `RCC_SYSROOT`, `RCC_INCLUDE_PATH`, or
  an equivalent target option;
- find AArch64 GCC builtin headers and startup objects;
- select `ld-linux-aarch64.so.1` as the dynamic loader and the corresponding
  AArch64 `crt1.o`, `Scrt1.o`, `crti.o`, `crtn.o`, and `libgcc` files;
- select an AArch64-capable linker such as `aarch64-linux-gnu-ld` or `ld.lld`,
  or accept an explicit `RCC_LINKER`; and
- support target-relative PIC/PIE/shared linking without changing the rule that
  rcc invokes the linker directly rather than a compiler link driver.

### Long double

Add an IEEE quad-precision `LongDoubleFormat` (16 bytes, 16-byte alignment) for
Linux AArch64. Cranelift has an `F128` IR type, but rcc still needs to decide
which arithmetic operations lower to it. The current x86-64 System V ABI also
rejects scalar x87 `long double` code generation while retaining declarations
and layouts. An acceptable first milestone may keep the same boundary for
AArch64, provided layouts and prototype handling are correct and unsupported
operations produce an explicit diagnostic.

### Backend and runtime

Enable the Cranelift `arm64` feature for cross builds, select the AArch64 ISA
from the target triple, and verify the ABI call-convention mapping against the
selected backend. Validate PIC/PIE/shared relocations, TLS, atomics, stack
probing, frame pointers, `setjmp`/`longjmp`, and the compiler-generated helper
calls on AArch64.

## Proposed milestones

1. **Target plumbing and minimal scalar objects.** Add the Linux AArch64
   `TargetSpec` and ABI discriminator, enable Cranelift `arm64`, split host and
   target selection, and make `--target` select the new target. Produce AArch64
   ELF objects for a minimal integer/pointer function. Exit criterion: unit
   tests pass and `readelf` reports ELF64 AArch64 objects with the expected
   symbols.

2. **Complete AAPCS64 ABI.** Implement scalar, aggregate, HFA/HVA, stack,
   indirect-result, variadic, and `va_list` plans; add ABI classification and
   call-plan unit tests. Exit criterion: cross-compiled ABI conformance
   programs pass when run under QEMU.

3. **Linux cross toolchain and linker.** Add target-aware sysroot, header,
   startup-object, dynamic-loader, and linker discovery. Support static and
   dynamic executables plus PIC/PIE/shared objects. Exit criterion: simple
   Linux AArch64 programs link and run under `qemu-aarch64` with an AArch64
   sysroot.

4. **Unwind and runtime parity.** Add AArch64 `.eh_frame`, quad `long double`
   layout/declarations, and the remaining runtime paths. Exit criterion:
   unwind/backtrace checks and targeted C tests pass.

5. **OSS validation and CI.** Run the zlib suite first, then Lua, under QEMU
   using the same streaming OSS harness. Add an x86-64 Ubuntu CI job that
   installs an AArch64 cross toolchain and QEMU user-mode, or use a native
   AArch64 runner when available. Exit criterion: the OSS suites pass under
   emulation and CI is green.

Later, and only after the Linux AArch64 target is stable:

- native AArch64 host support;
- Windows ARM64;
- macOS ARM64.

## Testing strategy

- Unit tests for target descriptions, predefined macros, ABI classification,
  call plans, variadic state, relocations, and unwind metadata.
- Compile-only Linux fixture tests that emit AArch64 ELF objects on an x86-64
  host; inspect machine type, sections, symbols, and relocations with `readelf`.
- QEMU user-mode execution with an AArch64 sysroot for linked programs and ABI
  conformance tests.
- Existing OSS suites: zlib is the first ecosystem candidate; Lua is a later,
  harder validation because it stresses variadic calls, floating point, and
  `longjmp`.

## Risks

- AAPCS64 aggregate, HFA/HVA, and variadic handling is the largest correctness
  risk; silent miscompilation is worse than an explicit unsupported-feature
  diagnostic.
- Unwind metadata has different register numbers, encodings, and relocations
  from x86-64.
- Linux cross-toolchain layouts vary between distributions; explicit sysroot
  support and clear diagnostics are essential.
- Quad-precision `long double` may require lowering work beyond adding a target
  layout.
- Cranelift AArch64 code generation is available, but rcc's ABI plans, stack
  layout, unwind writer, and runtime-helper assumptions must be validated with
  real linked programs.
- Running tests under QEMU is slower and does not cover everything a native
  AArch64 runner covers; both can be used later.

## Entry criteria

Implementation is intentionally deferred. Before starting:

1. The current C semantics work has reached the agreed completion checkpoint.
2. The maintainer explicitly starts the ARM64 milestone.
3. The first-target scope and initial limitations are accepted.
4. An AArch64 cross toolchain and sysroot, plus QEMU user-mode or a native
   AArch64 runner, are available for validation.
