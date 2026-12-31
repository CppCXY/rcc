# zlib upstream validation

This directory validates rcc against the official zlib implementation. The
harness builds zlib and zlib's own test programs with rcc, then runs those
programs.

The repository-wide entry point is `python3 oss_test/run.py`; see the
[OSS ecosystem test runner](../README.md) for suite selection and shared
options. zlib is also available as a standalone command.

## Quick start

From the repository root:

```sh
python oss_test/run.py zlib
```

or run only the zlib harness directly:

```sh
python oss_test/zlib/run.py
```

The default run tests zlib 1.4. It needs:

- Python 3.9 or newer (standard library only);
- a Rust toolchain with Cargo, because the script builds the current rcc;
- network access on the first run to download zlib;
- a Windows or Linux host, the targets supported by rcc.

On Windows, use `py -3 oss_test/run.py zlib` or
`py -3 oss_test\zlib\run.py`.

## What the script does

1. Builds the compiler with `cargo build --release --locked` and uses
   `target/release/rcc` (`rcc.exe` on Windows). Pass `--rcc PATH` to test an
   existing executable instead.
2. Downloads the official zlib source archive from `zlib.net` and verifies it
   against the SHA-256 value listed below. The shared download, verification,
   and extraction helpers live in [`oss_test/lib.py`](../lib.py).
3. Compiles the 15 sources that make up zlib's static library to object files
   with rcc. It also compiles the upstream `test/example.c`,
   `test/minigzip.c`, and `test/infcover.c` programs to object files. On Linux,
   the harness passes `-DHAVE_UNISTD_H=1`, matching what zlib's `configure`
   writes into `zconf.h` when `<unistd.h>` is present; this makes the POSIX
   declarations used by `gzlib.c` (`lseek`, `SEEK_*`) visible. The Windows
   `_WIN32` path uses `_lseeki64` from the UCRT headers and needs no extra
   define.
4. Links `example`, `minigzip`, and `infcover` from those objects using rcc.
5. Runs the upstream test programs:
   - `example` exercises `compress`/`uncompress`, gzip file I/O, `deflate` and
     `inflate`, streaming, `Z_SYNC_FLUSH`, and dictionaries. The harness checks
     the exit status, the reported zlib version, and the gzip file it writes.
   - `minigzip` runs the upstream pipe test
     `echo hello world | minigzip | minigzip -d`, checking that the decompressed
     bytes match the original. It also performs a binary file roundtrip through
     minigzip's file mode.
   - `infcover` runs zlib's inflate coverage assertions, including forced
     allocation failures and internal error paths. The harness checks a set of
     markers from throughout the program in addition to its exit status.

The exact rcc commands, compiler output, and complete test-program output are
streamed directly to stdout as they run. No log files are written. The runner
prints the zlib build time, test time, and total suite time, as well as each
test program's elapsed time.

## Test scope

The harness covers the static part of zlib's upstream `make test` target:
`example` and the `minigzip` pipe roundtrip. It also runs the upstream
`infcover` program, which zlib normally invokes through `make cover`, and adds
an explicit binary file roundtrip through `minigzip`.

The shared-library test (`testshared`), the separate 64-bit file-offset test
(`test64`), the example programs outside `test/`, and gcov coverage generation
are not part of this harness. `infcover` is built and run for its assertions;
no coverage instrumentation is requested and no `.gcda` report is produced.

## Files and caching

The default work directory is `target/oss_test/zlib`, which is ignored by Git:

```text
target/oss_test/zlib/
  downloads/zlib-1.4.tar.gz       verified upstream archive
  zlib-1.4/                       extracted upstream source
  build/objects/                  compiled zlib library objects
  build/test-objects/             compiled upstream test objects
  build/run/                      test output files from example and minigzip
  build/example.exe               linked test programs (no .exe on Linux)
  build/minigzip.exe
  build/infcover.exe
```

The archive and extracted source tree are reused while their checksums and
expected files remain valid. The build directory is recreated on every run so
that all objects and programs reflect the current compiler. Downloaded sources
and the build are separate, so `--clean` removes everything and starts from
fresh downloads.

## Options

| Option | Meaning |
| --- | --- |
| `--zlib-version VERSION` | zlib release to test (default: `1.4`) |
| `--rcc PATH` | Use an existing rcc executable instead of building the current source |
| `--work-dir PATH` | Change the cache and build directory |
| `--clean` | Remove the work directory before running |
| `--timeout SECONDS` | Timeout for each test program (default: `600`) |

## Supported releases

The checksum comes from the official [zlib home page](https://zlib.net/).

| zlib | Archive | SHA-256 |
| --- | --- | --- |
| 1.4 | `zlib-1.4.tar.gz` | `02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584` |

To add another release, add its official URL and checksum to `RELEASES` in
[`run.py`](run.py). The source tree must report the same version through
`ZLIB_VERSION` in its `zlib.h`.
