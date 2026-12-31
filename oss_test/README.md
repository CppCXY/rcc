# OSS ecosystem tests

This directory contains optional ecosystem tests that build open-source C
projects with rcc and run their own test suites. Lua and zlib are currently
registered; the runner is structured so that more projects can be added without
duplicating download, extraction, output streaming, or compiler-build code.

## Quick start

From the repository root:

```sh
python3 oss_test/run.py
python3 -m oss_test
python3 oss_test/run.py --list
python3 oss_test/run.py lua --lua-version 5.5.1
python3 oss_test/run.py zlib --zlib-version 1.4
python3 oss_test/run.py --rcc target/release/rcc
```

On Windows, use `py -3` instead of `python3`. With no suite name, the main
entry point runs every registered suite. With no `--rcc`, it builds the current
checkout once with `cargo build --release --locked` and passes that compiler to
each suite.

The default base work directory is `target/oss_test`; each suite uses a
subdirectory named after itself. The Lua and zlib suites therefore default to
`target/oss_test/lua` and `target/oss_test/zlib`, the same directories used by
their standalone runners. Downloads and extracted sources are cached there;
build outputs are recreated for each run. Every download is pinned to a
SHA-256 checksum. Build and test output is streamed directly to stdout; no log
files are written.

## Output and timing

Each build or test command is printed with its full combined stdout/stderr as
it runs. The runner also prints stage durations: `rcc build time`, per-suite
build and test times, and the overall `Total time`. Lua reports its own
`Lua build time`, `Lua test time`, and `Lua total time`, including the complete
upstream test output. zlib reports its build, test, and total suite times along
with per-program timings for `example`, `minigzip`, and `infcover`.

## Options

| Option | Meaning |
| --- | --- |
| `SUITE ...` | Run only the listed suites, in the given order (default: all). |
| `--list` | List registered suites and exit. |
| `--rcc PATH` | Use an existing rcc executable instead of building the current source. |
| `--work-dir PATH` | Base cache and build directory; suites use subdirectories. |
| `--clean` | Remove the whole base work directory before running. |
| `--timeout SECONDS` | Timeout passed to each suite's test run (default: 600). |

Suite-specific options are registered by the suite module. The Lua suite adds
`--lua-version`, and the zlib suite adds `--zlib-version`; see
[Lua validation](lua/README.md) and [zlib validation](zlib/README.md) for their
release tables and scopes.

## Layout

```text
oss_test/
  lib.py             shared download, extraction, output, and rcc build helpers
  run.py             main entry point and suite registry
  __main__.py        support for `python -m oss_test`
  tests/             unit tests for the runner and shared library
  lua/               Lua upstream suite
    run.py           Lua-specific suite and standalone CLI
  zlib/              zlib upstream suite
    run.py           zlib-specific suite and standalone CLI
```

`lib.py` is the shared library for everything that is not specific to one
upstream project:

- `download_verified` and `github_archive_url`/`download_github_archive` for
  pinned downloads with retry and SHA-256 verification;
- `extract_archive` and `ensure_extracted` for safe cached tar extraction;
- `run_command`, `run_streamed`, and `format_command` for command execution and
  live output streaming;
- `build_rcc`, `resolve_rcc`, and `describe_rcc` for the compiler under test;
- `prepare_work_dir` and `host_platform` for common environment handling.

## Adding a suite

1. Create `oss_test/<name>/` with an `__init__.py` and a `run.py` module.
2. Expose `NAME`, `DESCRIPTION`, `register_arguments(parser)`, and
   `run_suite(repo_root, rcc, work_dir, args)` from the module. The main runner
   has already resolved rcc and prepared the suite's work directory.
3. Add a `Suite(...)` entry to `SUITES` in `oss_test/run.py`.
4. Document the upstream version, download URL, and SHA-256 values, and use
   `oss_test.lib` for shared operations instead of copying them.

## CI

The GitHub Actions workflow [OSS Tests](../.github/workflows/oss.yml) runs on
`ubuntu-latest` only. It runs the Python unit tests for the runner and then
executes `python3 oss_test/run.py`, which currently exercises Lua and zlib on
Linux.
