#!/usr/bin/env python3
"""Run rcc's OSS ecosystem test suites."""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from oss_test import lib
from oss_test.lua import run as lua_run
from oss_test.zlib import run as zlib_run


@dataclass(frozen=True)
class Suite:
    name: str
    description: str
    module: ModuleType


# Keep this list in sync as more upstream projects are added under oss_test/.
# Each module exposes NAME, DESCRIPTION, register_arguments(parser), and
# run_suite(repo_root, rcc, work_dir, args).
SUITES = [
    Suite(lua_run.NAME, lua_run.DESCRIPTION, lua_run),
    Suite(zlib_run.NAME, zlib_run.DESCRIPTION, zlib_run),
]


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Available suites: " + ", ".join(suite.name for suite in SUITES),
    )
    parser.add_argument(
        "suites",
        nargs="*",
        metavar="SUITE",
        help="suite names to run (default: all available suites)",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="list available suites and exit",
    )
    parser.add_argument(
        "--rcc",
        metavar="PATH",
        help="existing rcc executable to use (skips cargo build)",
    )
    parser.add_argument(
        "--work-dir",
        metavar="PATH",
        help=(
            "base cache and build directory "
            "(default: <repo>/target/oss_test); each suite uses a subdirectory"
        ),
    )
    parser.add_argument(
        "--clean",
        action="store_true",
        help="remove the base work directory before running",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=600.0,
        metavar="SECONDS",
        help="timeout for each suite's test run (default: 600)",
    )
    for suite in SUITES:
        suite.module.register_arguments(parser)
    return parser


def select_suites(names: list[str]) -> list[Suite]:
    if not names:
        return list(SUITES)
    by_name = {suite.name: suite for suite in SUITES}
    unknown = [name for name in names if name not in by_name]
    if unknown:
        raise ValueError("unknown suite(s): " + ", ".join(unknown))
    # Preserve the requested order, ignoring duplicates.
    selected = []
    for name in names:
        suite = by_name[name]
        if suite not in selected:
            selected.append(suite)
    return selected


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.list:
        width = max(len(suite.name) for suite in SUITES)
        for suite in SUITES:
            print(f"{suite.name:<{width}}  {suite.description}")
        return 0
    try:
        selected = select_suites(args.suites)
    except ValueError as error:
        parser.error(str(error))
    if args.timeout <= 0:
        print("error: --timeout must be greater than zero", file=sys.stderr)
        return 1

    started = time.monotonic()
    repo = lib.repo_root()
    base_work_dir = (
        Path(args.work_dir).expanduser()
        if args.work_dir is not None
        else repo / "target" / "oss_test"
    )
    try:
        work_dir = lib.prepare_work_dir(repo, base_work_dir, clean=args.clean)
        print("OSS suites " + ", ".join(suite.name for suite in selected))
        print(f"repository {repo}")
        print(f"work dir   {work_dir}")
        rcc = lib.resolve_rcc(repo, args.rcc)
        print(f"rcc        {lib.describe_rcc(rcc)}")
        for suite in selected:
            suite_work_dir = work_dir / suite.name
            suite_work_dir.mkdir(parents=True, exist_ok=True)
            print(f"\n== {suite.name} ==")
            print(f"work dir   {suite_work_dir}")
            suite.module.run_suite(repo, rcc, suite_work_dir, args)
        print(f"\nPASS: {len(selected)} OSS test suite(s) passed.")
        print(f"Total time: {time.monotonic() - started:.2f} s", flush=True)
        return 0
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
