# Lua upstream validation

This directory validates rcc against the official Lua implementation. The harness
builds the `lua` interpreter with rcc and runs Lua's own test suite from the
matching upstream test archive.

The repository-wide entry point is `python3 oss_test/run.py`; see the
[OSS ecosystem test runner](../README.md) for suite selection and shared
options. Lua remains available as a standalone command as well.

## Quick start

From the repository root:

```sh
python oss_test/run.py lua
```

or run only the Lua harness directly:

```sh
python oss_test/lua/run.py
```

The default run tests Lua 5.5.0. It needs:

- Python 3.9 or newer (standard library only);
- a Rust toolchain with Cargo, because the script builds the current rcc;
- network access on the first run to download Lua;
- a Windows or Linux host, the targets supported by rcc.

On Windows, use `py -3 oss_test/run.py lua` or
`py -3 oss_test\lua\run.py`.

## What the script does

1. Builds the compiler with `cargo build --release --locked` and uses
   `target/release/rcc` (`rcc.exe` on Windows). Pass `--rcc PATH` to test an
   existing executable instead.
2. Downloads the official Lua source and test-suite archives. They are separate
   downloads from `lua.org`, and both are verified against the SHA-256 values
   listed below. The shared download, verification, and extraction helpers live
   in [`oss_test/lib.py`](../lib.py).
3. Extracts the archives and compiles every `src/*.c` file except `luac.c` into
   one `lua` executable using rcc. On Windows no extra flags are needed; on Linux
   the harness passes `-DLUA_USE_LINUX` while compiling and `-lm -ldl` while
   linking.
4. Checks that the new executable reports the requested Lua version.
5. Runs the official basic suite from the test directory:

   ```sh
   lua -e "_U=true" all.lua
   ```

   The run must exit with status 0 and contain the final `final OK !!!` marker.
   Native Windows runs use a generated test copy with `files.lua` skipped; see
   [Native Windows adaptation](#native-windows-adaptation).

The exact rcc command, compiler output, and complete test-suite output are
streamed directly to stdout as they run. No log files are written. The runner
prints the Lua build time, test time, and total suite time. On a failure, the
process exits with a non-zero status so the script can be used as a validation
step in CI.

## Test scope

The script runs Lua's official **basic user tests**. `_U=true` selects the mode
the Lua authors document for users of the test suite: it enables `_soft`, `_port`,
and `_nomsg`, so `all.lua` skips long or memory-consuming tests, non-portable
tests, and internal tests that would need the `T` library, and `main.lua` returns
without running the command-line shell tests.

The complete and internal suites are not run. They need the native helper
libraries under `libs/` and a Lua rebuilt with `ltests`, which is a separate
toolchain exercise.

### Native Windows adaptation

`files.lua` in the upstream Lua 5.5 test suites unconditionally opens
`/dev/null` and `/dev/full` to test flushing. Those are POSIX devices and do not
exist on native Windows, and the suite's `_U` and `_port` switches do not guard
that part of the file. The rest of the suite is unaffected.

On Windows, the harness therefore copies the extracted test tree to
`lua-<version>-tests-windows/` and replaces the `dofile('files.lua')` line in the
copy's `all.lua` with a comment. The downloaded archive and its verified
extraction stay untouched, and every other test file runs unchanged. The
adaptation is announced on the console and named in the final `PASS` line.
Linux runs use the extracted suite directly without any patching.

## Files and caching

The default work directory is `target/oss_test/lua`, which is already ignored by
Git:

```text
target/oss_test/lua/
  downloads/               verified upstream archives
  lua-5.5.0/               extracted source
  lua-5.5.0-tests/         extracted test suite
  lua-5.5.0-tests-windows/ generated Windows test copy (files.lua skipped)
  build/lua.exe            interpreter built by rcc
```

Downloads and extracted sources are reused while their checksums and expected
files remain valid. The interpreter is rebuilt on every run so that it always
reflects the current compiler. Build and test output goes to stdout rather
than to files in the work directory. `--clean` removes the work directory and
starts from fresh downloads.

## Options

| Option | Meaning |
| --- | --- |
| `--lua-version VERSION` | Lua release to test (default: `5.5.0`) |
| `--rcc PATH` | Use an existing rcc executable instead of building the current source |
| `--work-dir PATH` | Change the cache and build directory |
| `--clean` | Remove the work directory before running |
| `--timeout SECONDS` | Timeout for the test suite (default: `600`) |

## Supported releases

Checksums are taken from the official [Lua download area](https://www.lua.org/ftp/)
and [test-suite page](https://www.lua.org/tests/).

| Lua | Archive | SHA-256 |
| --- | --- | --- |
| 5.5.0 | `lua-5.5.0.tar.gz` | `57ccc32bbbd005cab75bcc52444052535af691789dba2b9016d5c50640d68b3d` |
| 5.5.0 | `lua-5.5.0-tests.tar.gz` | `5e47bbfad7db2965d69580e918ee64edeb8d8d32de404b8dae9ce5c6d76a1472` |
| 5.5.1 | `lua-5.5.1.tar.gz` | `1c4b4068d67061f2a2231ad2b5422e77acea1487ea9890f6320af614f4373dce` |
| 5.5.1 | `lua-5.5.1-tests.tar.gz` | `da07b543872dc0bb2ff12aabd0c248578d78df3eb6b67efdc537a46d455c7f31` |

To add another release, add its two official URLs and checksums to `RELEASES` in
[`run.py`](run.py). The source and test suite must match the same Lua release.
