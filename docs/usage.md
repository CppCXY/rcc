# Usage

## Requirements

Building rcc requires a Rust toolchain with Cargo. The release binary is written
to `target/release/rcc`, or `target\release\rcc.exe` on Windows.

Compiling and linking C programs also requires the target platform's installed
headers, libraries, and link tools:

- **Windows x64:** Visual Studio C/C++ Build Tools and the Windows SDK
  (including UCRT). Run from a developer command prompt or allow discovery to
  locate the installation through `vswhere`.
- **Linux x64:** libc development headers such as `libc6-dev`, Linux UAPI
  headers such as `linux-libc-dev`, and a GCC or Clang builtin-include
  directory. Linker discovery requires binutils or lld. `-S` requires `objdump`
  or `llvm-objdump`. Static linking additionally requires `libgcc.a` and
  `libgcc_eh.a`.

rcc does not run these C compilers to compile or preprocess source, and it does
not use their linker drivers. It reads installed headers and libraries and
invokes the linker and disassembler directly. Header search order and tool
selection are documented in [Platforms](platforms.md).

## Build and check

The crates.io package is named `rcc-rs`, while the installed executable keeps
the name `rcc`:

```sh
cargo install rcc-rs
```

To build from a checkout:

```sh
cargo build --release
cargo test --locked
```

The complete formatting, Clippy, and CI command set is in
[Testing](testing.md).

## Basic invocation

On Windows:

```powershell
rcc examples\hello.c -o hello.exe
rcc examples\hello.c -c -o hello.obj
rcc hello.obj -o hello.exe

rcc -E -I include -DFEATURE=1 -std=c17 source.c -o source.i
rcc -S source.c -o source.s
rcc -fsyntax-only source.c
```

On Linux:

```sh
rcc hello.c -o hello
rcc hello.c -c -o hello.o
rcc hello.o -o hello
```

Without `-o`, the default executable name is `a.exe` on Windows and `a.out` on
Linux; object files use `.obj` and `.o`, respectively. Several source files may
be compiled with `-c` in one invocation, with one object file produced per
source. Source files, existing object files, and static libraries can be
combined in a link invocation.

A runnable example is [examples/hello.c](../examples/hello.c).

## Command-line options

### Modes and output

| Option | Behavior |
| --- | --- |
| `-E` | Preprocess only; write to standard output or `-o`. |
| `-S` | Generate an object and emit a disassembly listing. |
| `-c` | Compile sources to object files without linking. |
| `-fsyntax-only` | Parse and type-check without writing an output file. |
| `-o <file>` | Set the output file. |
| `-MD`, `-MMD` | Write a compiler-style dependency file in `-c` mode. |
| `-MF <file>` | Select the dependency file name. |
| `-MT <target>` | Set the dependency target name. |

Dependency files are currently emitted only in `-c` mode. When `-MF` is omitted,
the dependency file is derived from the object output name by replacing its
extension with `.d`. `-MQ` is accepted as an alias for `-MT`.

### Preprocessor and language

| Option | Behavior |
| --- | --- |
| `-I <dir>`, `-I<dir>` | Add an include directory. |
| `-isystem <dir>` | Add a system include directory. |
| `-D <name>[=<value>]` | Define a macro. |
| `-U <name>` | Undefine a macro. |
| `-include <file>` | Force-include a header. |
| `-std=<std>` | Select `c89`, `c99`, `c11`, `c17` (default), or `c23`; the `gnu89`/`gnu99`/`gnu11`/`gnu17`/`gnu2x` spellings are also accepted. |
| `-x c` | Treat following inputs as C source; `-x none` restores extension-based input classification. |

### Target and optimization

`-m64` selects the x64 object model and is the only supported `-m` option;
`-m32` is rejected.

Optimization options are mapped to Cranelift's optimization levels:

| Options | Cranelift level |
| --- | --- |
| `-O0` | `none` |
| `-O`, `-O1`, `-O2`, `-O3`, `-Og` | `speed` |
| `-Os`, `-Oz` | `speed_and_size` |

The `-O1`, `-O2`, `-O3`, and `-Og` spellings do not request different
Cranelift levels. At `-O0`, rcc also skips its HIR inlining pass; all other
optimization levels run it before Cranelift code generation. rcc-specific
lowering and optimization behavior is described in
[Design](design.md#optimization-layering).

### Diagnostics

- `-Wall`, `-Wextra`: accepted diagnostic-policy options.
- `-Werror`: treat warnings as errors.
- `-w`: suppress warnings.
- Other `-W*` options are accepted for GCC compatibility. Currently, only
  `#warning` produces a warning.

### Linking

| Option | Behavior |
| --- | --- |
| `-l <name>`, `-l<name>` | Link a library. |
| `-L <dir>`, `-L<dir>` | Add a library search directory. |
| `-Wl,<arg>` | Forward arguments to the platform linker; comma-separated values are split. |
| `-Xlinker <arg>` | Forward one argument to the platform linker. |
| `-shared` | Produce a shared library. On Linux this enables PIC automatically. |
| `-pie` | Produce a PIE executable on Linux; enables PIC automatically. |
| `-no-pie` | Do not request a PIE executable (the Linux default is non-PIE). |
| `-static` | Request static linking. Supported on Linux; on Windows the CRT is already statically linked. |
| `-fPIC`, `-fpic`, `-fPIE`, `-fpie` | Enable PIC code generation on Linux. |
| `-fno-pic`, `-fno-PIE` | Explicitly disable PIC even when linking `-shared` or `-pie`. |

For example, use `-Wl,/SUBSYSTEM:CONSOLE` on Windows or
`-Wl,-rpath,/opt/lib` on Linux. Linker-specific arguments must match the
selected linker.

### Compatibility and information

- `-g`, `-g*`: accepted for compatibility; no debug information is emitted.
- `-f*`: compatibility switches are accepted; the PIC/PIE spellings above alter
  Linux code generation.
- `-pthread`: accepted for compatibility; it does not add linker arguments.
- `-x c`, `-x none`: select or reset explicit input-language classification.
- `--target=<triple>`: accepted only for the current platform's supported
  triple; unsupported targets produce an error.
- `-h`, `--help`, `--version`: print usage or version information.
- `-v`, `--verbose`: accepted and currently has no effect.

Unknown options outside the accepted compatibility forms produce an error
rather than being silently ignored. `-Wl,` arguments are platform-specific;
the driver does not translate arbitrary ELF switches into MSVC linker options.

## Environment variables

- `RCC_LINKER` selects the linker on both platforms.
- `RCC_DUMPBIN` (Windows) and `RCC_OBJDUMP` (Linux) select the disassembler used
  by `-S`.
- On Linux, `RCC_SYSROOT` redirects toolchain discovery to another root;
  `RCC_INCLUDE_PATH`, `CPATH`, and `C_INCLUDE_PATH` add include directories.

The exact search order, linker fallbacks, and Windows toolchain discovery rules
are in [Platforms](platforms.md).

## Current output limitations

`-S` writes a platform disassembler listing rather than GNU-style assembly that
can be fed back to an assembler. `-g` does not emit DWARF or CodeView data.
Linux supports non-PIE, PIE, shared, and static linking. `-shared` and `-pie`
use PIC code generation; an explicit `-fno-pic` disables it and may make the
link fail where PC-relative references cross preemptible symbols. See [Language
support](language-support.md#limitations) for the remaining language and target
limits.
