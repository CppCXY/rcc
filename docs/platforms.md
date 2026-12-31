# Platforms

rcc implements two platform targets: Windows x86-64 with the MSVC ABI and
Linux x86-64 with the System V ABI. The platform layer supplies target facts,
header and library discovery, linker selection, disassembly, and unwind
policy. System headers and libraries are taken from the host installation; rcc
does not invoke a C compiler or compiler link driver to obtain or use them.

## Platform contract

The `Platform` trait provides:

- the target triple, architecture, operating system, data model, and ABI;
- compatibility macros needed by system headers;
- system include paths and header search behavior;
- linking and disassembly;
- default object extension and executable name.

`platform::current` selects the implementation for the host. Target layout
facts come from `TargetSpec`, so the front end and HIR use the selected data
model rather than assuming one set of type sizes.

Apple AArch64 has target-description and data-model constants only. There is no
macOS platform implementation, ABI plan, or unwind support.

## Windows x86-64

### Target and ABI

- Triple: `x86_64-pc-windows-msvc`.
- Object format: COFF.
- Data model: `long` is 32 bits; `long double` has the same representation as
  `double`.
- Aggregates of 1, 2, 4, or 8 bytes are passed and returned by value in general
  registers. Larger aggregates are passed by reference or returned through a
  hidden return pointer.
- Variadic function definitions, GCC-style `__builtin_va_*` operations, and the
  hidden stack-pointer argument required by `setjmp` are implemented.
- Generated functions carry `.pdata` and `.xdata` records for Windows x64
  unwinding.

### Headers and libraries

Headers and libraries come from Visual Studio, the Windows SDK, and UCRT.
Discovery uses `cpp_toolchain`'s MSVC layout support:

- an existing developer environment's `INCLUDE` is honored first; otherwise
  discovery queries `vswhere` and inspects the installed toolset and SDK;
- x64 library directories come from the toolset, ATL/MFC (when present), the
  UCRT and UM SDK directories, and the `LIB` environment variable;
- no compiler executable is run during discovery.

The Windows platform defines `_NO_CRT_STDIO_INLINE` and provides compatible
built-in attributes and `__pragma(...)` handling so that UCRT headers can be
parsed without requiring their unsupported inline wrapper functions. The
linker also supplies `legacy_stdio_definitions.lib` for the corresponding old
stdio entry points, along with `libcmt`, `oldnames`, and `kernel32`.

### Linker and disassembler

The platform invokes the MSVC-compatible linker directly:

- `RCC_LINKER` selects an explicit executable;
- otherwise `link.exe` is preferred, followed by `lld-link.exe` in the detected
  toolset directory;
- `-shared` is translated to `/DLL`;
- `-l`, `-L`, and `-Wl,` arguments are translated to MSVC linker options.

`-S` uses `dumpbin.exe` from the detected toolset. `RCC_DUMPBIN` selects a
different disassembler.

## Linux x86-64

### Target and ABI

- Triple: `x86_64-unknown-linux-gnu`.
- Object format: ELF.
- Data model: LP64; `long double` is modeled as 16-byte x87 extended precision.
- Aggregates are classified over at most two eightbytes as INTEGER and/or SSE.
  If every register required by an aggregate is available, it is passed in
  those registers; if any required register is unavailable, the whole argument
  is passed on the stack.
- Aggregates larger than 16 bytes, unaligned aggregates, and aggregates
  containing x87 `long double` use MEMORY classification. Large stack-passed
  aggregates are copied by value. Large aggregate returns use a hidden `sret`
  pointer.
- Variadic calls use a raw thunk to set `%al`. Variadic definitions save the
  general-purpose and XMM register save areas, and `va_start`, `va_arg`,
  `va_end`, and `va_copy` follow the System V 24-byte `__va_list_tag` layout.
- The backend emits `.eh_frame` through `cranelift-object` and retains frame
  pointers by default. Linux `setjmp`/`longjmp` are ordinary libc calls and do
  not use the Windows hidden stack-pointer convention.

Scalar x87 `long double` code generation is not implemented; see
[Language support](language-support.md#limitations) for the exact boundaries.

### Headers and libraries

Discovery starts at `/`, or at the root named by `RCC_SYSROOT`. It does not run
`gcc` or `cc` to print search paths. Instead it:

- adds directories from `RCC_INCLUDE_PATH` and `CPATH`;
- scans GCC installation directories, including
  `usr/lib/gcc/<x86_64-triple>/<version>/include` and `include-fixed`, selecting
  an x86-64 installation; if no suitable GCC include directory is found, it
  tries Clang resource include directories;
- adds `/usr/local/include`, `/usr/include/x86_64-linux-gnu`, and
  `/usr/include` where present;
- appends directories from `C_INCLUDE_PATH`;
- scans standard library directories for `crt1.o`, `crti.o`, `crtn.o`, libc,
  the GCC runtime libraries, and the x86-64 dynamic loader.

For glibc header parsing, common TS 18661-3 floating-point spellings
(`_Float32`, `_Float64`, `_Float32x`, `_Float64x`, and `_Float128`) are mapped
to rcc's existing floating-point types. This only makes those declarations
parseable; it does not provide full code generation for `_Float128` or x87
values.

### Linker and disassembler

The Linux platform builds linker arguments itself:

- executable links include `crt1.o` (or `Scrt1.o` for PIE), `crti.o`, input
  objects, the requested libraries, `-lc`, and `crtn.o`;
- PIE and shared links use `crtbeginS.o`/`crtendS.o` when those files are
  present beside the installed startup objects;
- static links add the discovered GCC library directory and `-lgcc`/`-lgcc_eh`
  to the library group, using `libgcc.a` in that directory as the signal;
- `RCC_LINKER` selects an explicit linker; otherwise rcc tries `ld`, `ld.lld`,
  `ld.gold`, and `ld.bfd`.

`-S` uses `objdump` (or `llvm-objdump`) to disassemble a generated object.
`RCC_OBJDUMP` selects an explicit disassembler.

Linux supports non-PIE executables, PIE executables, shared objects, and static
executables. `-shared` and `-pie` select position-independent code
automatically. `-fPIC`, `-fpic`, `-fPIE`, and `-fpie` are also accepted, while
`-fno-pic` and `-fno-pie` explicitly select non-PIC code generation. ELF
`.eh_frame` uses PC-relative addresses and section-relative function references
so that it is valid in both executables and shared objects.

## Environment variables

| Variable | Platform | Effect |
| --- | --- | --- |
| `RCC_LINKER` | Windows, Linux | Select the linker executable. |
| `RCC_DUMPBIN` | Windows | Select the disassembler used by `-S`. |
| `RCC_OBJDUMP` | Linux | Select the disassembler used by `-S`. |
| `RCC_SYSROOT` | Linux | Use an alternate root for headers, libraries, startup objects, and loader discovery. |
| `RCC_INCLUDE_PATH` | Linux | Add include directories at the beginning of the include search path. |
| `CPATH` | Linux | Add include directories after `RCC_INCLUDE_PATH`, before GCC/Clang builtin include directories. |
| `C_INCLUDE_PATH` | Linux | Add include directories after the standard system directories. |
| `INCLUDE` | Windows | Used as the existing developer-environment include set during MSVC discovery. |
| `LIB` | Windows | Adds x64 library directories to the discovered MSVC set. |

## Current platform limitations

- System V stack-passed aggregates requiring more than 16-byte alignment are
  not supported and produce an error.
- macOS arm64 is not an implemented target.
- Only x86-64 platforms are implemented; 32-bit targets are rejected. Linux
  AArch64 is planned but deferred; see the [ARM64 support plan](arm64-plan.md).
