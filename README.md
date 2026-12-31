# rcc

rcc is an experimental C compiler written in Rust for x86-64. Its compiler
pipeline is implemented in this repository: it preprocesses and parses C,
performs semantic analysis, lowers the syntax tree into an arena-based
high-level intermediate representation (HIR), and generates native object files
with Cranelift.

rcc provides a GCC-compatible command line and predefined-macro environment.
Compilation and preprocessing do not invoke GCC, Clang, or MSVC `cl`, and
linking does not use a GCC or Clang link driver. System headers, libraries,
linkers, and disassemblers come from the local installation.

The current project is only intended to verify whether the parsing functionality of cpp_parser and cpp_toolchain is correct. Since supporting C++ requires many features to be implemented, there are no plans to do so.

## Supported targets

| Target | Triple | ABI | Object format |
| --- | --- | --- | --- |
| Windows x86-64 | `x86_64-pc-windows-msvc` | x64 MSVC | COFF |
| Linux x86-64 | `x86_64-unknown-linux-gnu` | System V AMD64 | ELF |

No other targets are currently implemented.

## Capabilities

- GCC-style driver with preprocessing, compilation, syntax-only, dependency
  generation, and linking modes.
- Multiple source files, object files, and static libraries in one link
  invocation (`.obj`/`.lib` on Windows, `.o`/`.a` on Linux).
- Windows x64 and System V x64 calling conventions, including aggregate and
  variadic argument handling, with platform-specific unwind information.
- A C subset covering declarations, structs, unions, arrays, function
  pointers, control flow, initializers, and GCC-style variadic builtins.

## Requirements

Building rcc requires a Rust toolchain. Building and linking C programs also
requires:

- **Windows:** Visual Studio C/C++ Build Tools and the Windows SDK/UCRT.
- **Linux:** libc and Linux UAPI headers, GCC or Clang builtin headers, and
  binutils or lld. Disassembly requires `objdump` or `llvm-objdump`; static
  linking additionally requires `libgcc.a` and `libgcc_eh.a`.

See [Usage](docs/usage.md) for prerequisites and examples, and
[Platforms](docs/platforms.md) for toolchain discovery.

## Quick start

The crates.io package is named `rcc-rs`; it installs the `rcc` executable:

```sh
cargo install rcc-rs
```

To build the compiler from this checkout:

```sh
cargo build --release

# Linux
./target/release/rcc examples/hello.c -o hello
./hello
```

On Windows:

```powershell
cargo build --release
.\target\release\rcc.exe examples\hello.c -o hello.exe
.\hello.exe
```

## Documentation

- [Design](docs/design.md): compiler architecture, design decisions, and
  differences from GCC/Clang-based toolchains.
- [Usage](docs/usage.md): requirements, command-line interface, and examples.
- [Language support](docs/language-support.md): supported C features,
  builtins, and limitations.
- [Platforms](docs/platforms.md): ABI details, toolchain discovery,
  environment variables, and linking.
- [Testing](docs/testing.md): test coverage, optional fixtures, and CI
  workflows.
- [OSS tests](oss_test/README.md): optional upstream ecosystem tests for Lua
  and zlib, including the Linux-only OSS test workflow.
- [ARM64 plan](docs/arm64-plan.md): deferred Linux AArch64 cross-compilation
  plan; not currently being implemented.
