#!/usr/bin/env python3
"""Download, build, and test upstream Lua with rcc.

The script builds rcc, downloads and verifies the official Lua source and
test-suite archives, compiles the Lua interpreter with rcc, and runs Lua's
basic upstream test suite. Generated files stay in a work directory under
target/ by default. On native Windows, files.lua is skipped in a generated test
copy because it depends on POSIX /dev devices.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from oss_test import lib


NAME = "lua"
DESCRIPTION = "Build and run Lua's upstream basic test suite"


@dataclass(frozen=True)
class Release:
    source_url: str
    source_sha256: str
    tests_url: str
    tests_sha256: str


# Checksums come from https://www.lua.org/ftp/ and https://www.lua.org/tests/.
RELEASES = {
    "5.5.0": Release(
        source_url="https://www.lua.org/ftp/lua-5.5.0.tar.gz",
        source_sha256="57ccc32bbbd005cab75bcc52444052535af691789dba2b9016d5c50640d68b3d",
        tests_url="https://www.lua.org/tests/lua-5.5.0-tests.tar.gz",
        tests_sha256="5e47bbfad7db2965d69580e918ee64edeb8d8d32de404b8dae9ce5c6d76a1472",
    ),
    "5.5.1": Release(
        source_url="https://www.lua.org/ftp/lua-5.5.1.tar.gz",
        source_sha256="1c4b4068d67061f2a2231ad2b5422e77acea1487ea9890f6320af614f4373dce",
        tests_url="https://www.lua.org/tests/lua-5.5.1-tests.tar.gz",
        tests_sha256="da07b543872dc0bb2ff12aabd0c248578d78df3eb6b67efdc537a46d455c7f31",
    ),
}
DEFAULT_VERSION = "5.5.0"
SUCCESS_MARKER = "final OK !!!"
WINDOWS_TEST_NOTE = (
    "native Windows: files.lua skipped by the harness because it depends on POSIX /dev devices"
)


def prepare_windows_tests(tests_dir: Path, work_dir: Path, version: str) -> Path:
    """Copy the test suite and skip files.lua, whose /dev tests need POSIX."""
    adapted_dir = work_dir / f"lua-{version}-tests-windows"
    if adapted_dir.is_dir():
        shutil.rmtree(adapted_dir)
    elif adapted_dir.exists():
        adapted_dir.unlink()
    shutil.copytree(tests_dir, adapted_dir)

    all_lua = adapted_dir / "all.lua"
    source = all_lua.read_text(encoding="utf-8")
    call = "dofile('files.lua')\n"
    if source.count(call) != 1:
        raise RuntimeError(
            f"cannot adapt Lua {version} tests for Windows: all.lua does not contain "
            "the expected dofile('files.lua') call"
        )
    replacement = (
        "-- skipped on native Windows by the rcc Lua harness: "
        "files.lua needs POSIX /dev devices\n"
    )
    with all_lua.open("w", encoding="utf-8", newline="\n") as output:
        output.write(source.replace(call, replacement))
    print("adapted    all.lua: files.lua skipped on native Windows")
    return adapted_dir


def build_lua(
    rcc: Path, source_dir: Path, build_dir: Path, log_path: Path, platform: str
) -> Path:
    executable = build_dir / ("lua.exe" if platform == "windows" else "lua")
    sources = sorted(
        path for path in (source_dir / "src").glob("*.c") if path.name != "luac.c"
    )
    if not sources:
        raise RuntimeError(f"no Lua sources found in {source_dir / 'src'}")

    command = [str(rcc)]
    if platform == "linux":
        command.append("-DLUA_USE_LINUX")
    command.extend(str(path) for path in sources)
    command.extend(["-o", str(executable)])
    if platform == "linux":
        command.extend(["-lm", "-ldl"])

    print(f"building   Lua ({len(sources)} source files)", flush=True)
    completed = lib.run_command(command)
    lib.save_log(log_path, command, completed.stdout)
    if completed.returncode != 0:
        lib.print_output_tail(completed.stdout, 80)
        raise RuntimeError(
            f"rcc failed to build Lua (exit code {completed.returncode}); "
            f"full build log: {log_path}"
        )
    if not executable.is_file():
        raise RuntimeError(f"rcc reported success but did not create {executable}")
    return executable


def check_lua_version(lua: Path, version: str) -> None:
    completed = lib.run_command([str(lua), "-v"])
    output = completed.stdout.strip()
    if completed.returncode != 0 or f"Lua {version}" not in output:
        raise RuntimeError(
            f"built interpreter does not report Lua {version} "
            f"(exit code {completed.returncode}): {output!r}"
        )
    print(f"           {output.splitlines()[0] if output else 'Lua ' + version}")


def run_test_suite(
    lua: Path, tests_dir: Path, log_path: Path, timeout: float, note: str | None = None
) -> None:
    command = [str(lua), "-e", "_U=true", "all.lua"]
    print(f"testing    Lua basic upstream suite ({tests_dir})", flush=True)
    try:
        completed = subprocess.run(
            command,
            cwd=tests_dir,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        output = error.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", "replace")
        lib.save_log(log_path, command, output, note)
        lib.print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite timed out after {timeout:g} seconds; log: {log_path}"
        ) from None
    output = completed.stdout
    lib.save_log(log_path, command, output, note)
    if completed.returncode != 0:
        lib.print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite failed with exit code {completed.returncode}; "
            f"full log: {log_path}"
        )
    if SUCCESS_MARKER not in output:
        lib.print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite exited successfully but did not print "
            f"'{SUCCESS_MARKER}'; full log: {log_path}"
        )
    print(f"           {SUCCESS_MARKER}")
    print(f"log        {log_path}")


def register_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--lua-version",
        default=DEFAULT_VERSION,
        choices=sorted(RELEASES),
        metavar="VERSION",
        help=f"Lua release to test (default: {DEFAULT_VERSION})",
    )


def run_suite(
    repo_root: Path,
    rcc: Path,
    work_dir: Path,
    args: argparse.Namespace,
) -> None:
    """Compile and run Lua using an already resolved rcc and work directory."""
    del repo_root  # The suite does not need repository paths after rcc is resolved.
    if args.timeout <= 0:
        raise RuntimeError("--timeout must be greater than zero")
    version = args.lua_version
    release = RELEASES.get(version)
    if release is None:
        raise RuntimeError(f"unsupported Lua version: {version}")
    platform = lib.host_platform()

    downloads = work_dir / "downloads"
    source_archive = downloads / f"lua-{version}.tar.gz"
    tests_archive = downloads / f"lua-{version}-tests.tar.gz"
    source_dir = work_dir / f"lua-{version}"
    tests_dir = work_dir / f"lua-{version}-tests"
    build_dir = work_dir / "build"
    log_dir = work_dir / "logs"
    build_dir.mkdir(parents=True, exist_ok=True)
    log_dir.mkdir(parents=True, exist_ok=True)

    lib.download_verified(release.source_url, source_archive, release.source_sha256)
    lib.download_verified(release.tests_url, tests_archive, release.tests_sha256)
    lib.ensure_extracted(
        source_archive,
        work_dir,
        source_dir,
        ("src/lua.c", "src/lapi.c", "src/luaconf.h"),
    )
    lib.ensure_extracted(
        tests_archive,
        work_dir,
        tests_dir,
        ("all.lua", "math.lua", "constructs.lua"),
    )
    test_dir = tests_dir
    test_note = None
    if platform == "windows":
        test_dir = prepare_windows_tests(tests_dir, work_dir, version)
        test_note = WINDOWS_TEST_NOTE

    lua = build_lua(rcc, source_dir, build_dir, log_dir / "lua-build.log", platform)
    check_lua_version(lua, version)
    run_test_suite(lua, test_dir, log_dir / "basic-tests.log", args.timeout, test_note)

    skipped = " (files.lua skipped on Windows)" if platform == "windows" else ""
    print(
        f"\nPASS: Lua {version} built with rcc and passed the upstream basic test suite{skipped}."
    )


def run(args: argparse.Namespace) -> int:
    if args.timeout <= 0:
        raise RuntimeError("--timeout must be greater than zero")
    if args.lua_version not in RELEASES:
        raise RuntimeError(f"unsupported Lua version: {args.lua_version}")

    repo_root = lib.repo_root()
    work_dir = (
        Path(args.work_dir).expanduser()
        if args.work_dir is not None
        else repo_root / "target" / "oss_test" / "lua"
    )
    work_dir = lib.prepare_work_dir(repo_root, work_dir, clean=args.clean)

    print(f"rcc Lua validation: Lua {args.lua_version}")
    print(f"repository {repo_root}")
    print(f"work dir   {work_dir}")
    rcc = lib.resolve_rcc(repo_root, args.rcc)
    print(f"rcc        {lib.describe_rcc(rcc)}")
    run_suite(repo_root, rcc, work_dir, args)
    return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    register_arguments(parser)
    parser.add_argument(
        "--rcc",
        metavar="PATH",
        help="existing rcc executable to use (skips cargo build)",
    )
    parser.add_argument(
        "--work-dir",
        metavar="PATH",
        help="cache, build, and log directory (default: <repo>/target/oss_test/lua)",
    )
    parser.add_argument(
        "--clean",
        action="store_true",
        help="remove the work directory before running (downloads and builds from scratch)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=600.0,
        metavar="SECONDS",
        help="timeout for the Lua test suite (default: 600)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        return run(args)
    except subprocess.CalledProcessError as error:
        print(
            f"error: command failed with exit code {error.returncode}: {error.cmd}",
            file=sys.stderr,
        )
        return error.returncode or 1
    except (RuntimeError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("error: interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
