# Testing

## Local checks

Run the same checks as CI before committing:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
python3 -m unittest discover -s oss_test/tests -t . -v
python3 oss_test/run.py
```

## Test suites

### Unit tests

Unit tests live beside the implementation. They cover type interning and
qualifiers, GCC predefined macros and feature queries, lowering support,
System V ABI classification and argument/return planning, Linux linker
argument expansion, and object generation.

The System V ABI tests and the Cranelift object tests can run on either host
operating system. The object tests use a test platform for Linux and inspect
generated ELF objects, including `.eh_frame` and variadic thunks.
They also exercise thread-local and atomic access generation for the Linux
target, PIC GOT/PLT references, and PC-relative `.eh_frame` relocations.

### Windows integration tests

The integration target in `tests/driver.rs` is enabled only on Windows x64. It
compiles, links, and runs generated programs. Coverage includes:

- stdio programs, variadic calls and definitions, and aggregate calling
  conventions;
- local includes, macro operators, guarded recursive includes, `#include`,
  `-include`, and GCC-style driver options;
- multi-file compilation, dependency files, and linking existing objects;
- Windows COFF unwinding, `setjmp`/`longjmp`, and volatile locals across
  `longjmp`;
- computed goto, label tables, dense switch tables, and deep left-associative
  expressions;
- optimized inlining semantics, goto/computed-goto scope cleanup, deferred
  label-table dispatch, and non-negative range/index optimizations at `-O2`;
- bit-fields, variable-length arrays, `_Generic`, wide and Unicode literals,
  chained designated initializers, functions returning function pointers,
  complex `va_arg` declarators, atomic operations, thread-local storage, and
  `_Alignas` alignment, including their diagnostic paths;
- GCC-style atomic builtins (generic pointer forms, fences, lock-free queries,
  `__sync` compare-and-swap and lock operations), GCC `stdatomic.h`-style
  wrapper macros, GNU statement expressions, `__auto_type`, and
  `typeof`/`__typeof__`;
- type qualifiers, long double declarations, and target-sized integer types;
- compilation and execution with an empty `PATH` and with `CC`, `CXX`,
  `RCC_LINKER`, and `RCC_DUMPBIN` removed, demonstrating that no external
  compiler is required;
- disassembly through the installed MSVC toolchain without LLVM or Clang on
  `PATH`.

Because these tests link with the MSVC toolchain and execute Windows
executables, they do not run on Linux. The Ubuntu CI job in `ci.yml` runs the
unit tests; the separate OSS Tests workflow builds and runs upstream Lua and
zlib on Linux, exercising the Linux compiler, linker, and generated executables
there.

## OSS ecosystem tests

Optional ecosystem suites live under `oss_test/`. They build upstream C
projects with rcc and run the projects' own tests. The main entry point and
shared helpers are described in [OSS ecosystem tests](../oss_test/README.md).

```sh
# all registered suites (currently Lua and zlib)
python3 oss_test/run.py

# list available suites
python3 oss_test/run.py --list

# one suite, using an already built compiler
python3 oss_test/run.py lua --rcc target/release/rcc
python3 oss_test/run.py zlib --rcc target/release/rcc

# unit tests for the runner and shared download/verification library
python3 -m unittest discover -s oss_test/tests -t . -v
```

The [OSS Tests workflow](../.github/workflows/oss.yml) runs on
`ubuntu-latest` only. It runs the Python unit tests and then all registered
suites through the main entry point. Suite build commands and complete test
output are streamed directly to stdout together with stage and total timings;
the runner does not create log files.

## Optional Linux fixtures

The Linux fixture tests are marked ignored because they require local fixture
files. Set the following environment variables and run the ignored tests:

```sh
RCC_TEST_LINUX_SYSROOT=/path/to/sysroot \
RCC_TEST_GCC_INCLUDE=/path/to/sysroot/usr/lib/gcc/x86_64-linux-gnu/12/include \
RCC_TEST_LUA_SRC=/path/to/lua-5.5.0/src \
RCC_TEST_ZLIB_SRC=/path/to/zlib-1.4 \
RCC_TEST_ZLIB_OBJECT_DIR=/path/to/zlib-objects \
cargo test -- --ignored
```

- `RCC_TEST_LINUX_SYSROOT` and `RCC_TEST_GCC_INCLUDE` enable Linux header
  discovery and compilations of real system headers. They are required by the
  Linux environment test and the system-header compilation test.
- `RCC_TEST_LUA_SRC` additionally enables compilation of Lua Linux sources.
  The test compiles the sources to object files but does not link or execute
  them.
- `RCC_TEST_LUA_OBJECT_DIR` optionally saves each compiled Lua object file for
  later inspection or manual linking.
- `RCC_TEST_ZLIB_SRC` additionally enables compilation of zlib's 15 library
  sources and its `test/example.c`, `test/minigzip.c`, and `test/infcover.c`
  programs for Linux. The test passes `HAVE_UNISTD_H=1`, which zlib's
  `configure` would record in `zconf.h`, and compiles the sources to ELF
  objects without linking or executing them.
- `RCC_TEST_ZLIB_OBJECT_DIR` optionally saves each compiled zlib object file
  for later inspection or manual linking.
- `RCC_TEST_KEEP_ELF` optionally writes ELF objects from the cross-target
  object tests to a file for inspection.

These tests validate System V ABI object generation and can run on a non-Linux
host when the fixture paths are available.

## cJSON acceptance test

The cJSON 1.7.18 sources are a local acceptance corpus and are not committed.
The repository ignores `corpus/`. To enable the test, place upstream `cJSON.c`
and `cJSON.h` in that directory:

```text
corpus/
  cJSON.c
  cJSON.h
```

The Windows integration test compiles the full cJSON implementation (about
2,700 lines) with an embedded smoke program using `-O2` and
`-DCJSON_HIDE_SYMBOLS`. It checks:

- parsing of objects, arrays, numbers, booleans, and null;
- `cJSON_PrintUnformatted` round trips;
- `cJSON_CreateObject`, `cJSON_Add*`, and `cJSON_Duplicate`;
- strict string comparison of the constructed output.

The test is not marked ignored. If the two corpus files are absent, it prints a
skip message and returns without compiling cJSON. Run it explicitly with:

```powershell
cargo test --test driver compiles_real_cjson_parser_and_printer -- --nocapture
```

## Continuous integration

### CI workflow

[.github/workflows/ci.yml](../.github/workflows/ci.yml) runs on pushes to
`master` and `main`, on pull requests, and on manual dispatch:

- **Format** (`ubuntu-latest`): `cargo fmt --all -- --check`.
- **Clippy and test** (`ubuntu-latest` and `windows-latest`):
  `cargo clippy --all-targets --locked -- -D warnings` followed by
  `cargo test --locked`.

The Windows job runs both unit and integration tests. The Ubuntu job runs the
unit tests, which include System V ABI and ELF object-generation checks, but
not the Windows-only integration target.

### Build workflow

[.github/workflows/build.yml](../.github/workflows/build.yml) runs on manual
dispatch and on pushes of `v*` tags. It builds release binaries for the two
supported x64 targets with
`cargo build --release --locked --target <target>` and uploads them as workflow
artifacts:

| Runner | Target | Artifact | Binary |
| --- | --- | --- | --- |
| `ubuntu-latest` | `x86_64-unknown-linux-gnu` | `rcc-linux-x64` | `target/x86_64-unknown-linux-gnu/release/rcc` |
| `windows-latest` | `x86_64-pc-windows-msvc` | `rcc-windows-x64` | `target/x86_64-pc-windows-msvc/release/rcc.exe` |

On a `v*` tag push, a release job downloads both artifacts, packages Linux as
`tar.gz` and Windows as `zip`, and creates or updates the GitHub Release for
that tag. The release assets are:

| Release asset | Built from |
| --- | --- |
| `rcc-linux-x64.tar.gz` | the Linux x64 artifact |
| `rcc-windows-x64.zip` | the Windows x64 artifact |

Manual dispatch on a branch only uploads workflow artifacts; a manual run whose
selected ref is a tag uses the same release path. The build workflow currently
publishes only the Linux x64 and Windows x64 targets. The release action uses
the repository secret `RELEASE` when it is configured, and otherwise falls back
to the workflow's `github.token`.

### Publish workflow

[.github/workflows/publish.yml](../.github/workflows/publish.yml) runs on pushes
of `v*` tags. It verifies that the tag is `v` followed by the package version
in `Cargo.toml`, requires the repository secret `CARGO_REGISTRY_TOKEN`, runs
`cargo test --locked`, and then publishes with `cargo publish --locked`. The
published package is named `rcc-rs` and installs an executable named `rcc`.

Before the first release, create a crates.io API token with publish permission
and add it as the `CARGO_REGISTRY_TOKEN` repository secret. Crate versions are
immutable: bump the `Cargo.toml` version, commit it, push a tag such as
`v0.1.0`, and let the workflow publish that exact tag. GitHub Release binaries
are handled separately by the Build workflow.
