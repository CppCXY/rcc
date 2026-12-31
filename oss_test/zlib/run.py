#!/usr/bin/env python3
"""Download, build, and test upstream zlib with rcc.

The script builds rcc, downloads and verifies the official zlib source archive,
compiles zlib and its upstream test programs with rcc, and runs the tests.
Generated files stay in a work directory under target/ by default.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from oss_test import lib


NAME = "zlib"
DESCRIPTION = "Build and run zlib's upstream example, minigzip, and infcover tests"


@dataclass(frozen=True)
class Release:
    source_url: str
    source_sha256: str


# Checksum comes from the official release at https://zlib.net/.
RELEASES = {
    "1.4": Release(
        source_url="https://zlib.net/zlib-1.4.tar.gz",
        source_sha256="02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584",
    ),
}
DEFAULT_VERSION = "1.4"

# The files that make up the static zlib library in Makefile.in (OBJZ and OBJG).
LIBRARY_SOURCES = (
    "adler32.c",
    "crc32.c",
    "deflate.c",
    "infback.c",
    "inffast.c",
    "inflate.c",
    "inftrees.c",
    "trees.c",
    "zutil.c",
    "compress.c",
    "uncompr.c",
    "gzclose.c",
    "gzlib.c",
    "gzread.c",
    "gzwrite.c",
)
TEST_PROGRAMS = ("example", "minigzip", "infcover")
REQUIRED_FILES = (
    "zlib.h",
    "Makefile.in",
    "test/example.c",
    "test/minigzip.c",
    "test/infcover.c",
)


def verify_source_version(source_dir: Path, version: str) -> None:
    header = (source_dir / "zlib.h").read_text(encoding="utf-8", errors="replace")
    marker = f'#define ZLIB_VERSION "{version}"'
    if marker not in header:
        raise RuntimeError(
            f"the extracted zlib source does not report version {version}"
        )
    print(f"using      zlib {version}")


def configure_macros(platform: str) -> tuple[str, ...]:
    """Return the definitions zlib's configure script would put in zconf.h."""
    if platform == "linux":
        # configure changes the HAVE_UNISTD_H placeholder in zconf.h when
        # unistd.h exists. Linux needs it for lseek and SEEK_*, while the
        # _WIN32 branch gets the equivalent declarations from io.h.
        return ("HAVE_UNISTD_H=1",)
    return ()


def compile_source(
    rcc: Path,
    source_dir: Path,
    source: Path,
    object_file: Path,
    macros: tuple[str, ...],
) -> None:
    command = [str(rcc), "-c"]
    command.extend(f"-D{macro}" for macro in macros)
    command.extend(
        ["-I", str(source_dir), str(source), "-o", str(object_file)]
    )
    completed = lib.run_streamed(command)
    if completed.returncode != 0:
        raise RuntimeError(
            f"rcc failed to compile {source.name} (exit code {completed.returncode})"
        )
    if not object_file.is_file():
        raise RuntimeError(
            f"rcc reported success but did not create {object_file.name}"
        )


def build_zlib(
    rcc: Path,
    source_dir: Path,
    build_dir: Path,
    platform: str,
    version: str,
) -> dict[str, Path]:
    if build_dir.exists():
        shutil.rmtree(build_dir)
    object_dir = build_dir / "objects"
    test_object_dir = build_dir / "test-objects"
    object_dir.mkdir(parents=True)
    test_object_dir.mkdir(parents=True)
    object_suffix = ".obj" if platform == "windows" else ".o"
    executable_suffix = ".exe" if platform == "windows" else ""

    print(
        f"building   zlib {version} ({len(LIBRARY_SOURCES)} library sources, "
        f"{len(TEST_PROGRAMS)} test programs)",
        flush=True,
    )
    started = time.monotonic()
    macros = configure_macros(platform)
    library_objects = []
    print(f"compiling  {len(LIBRARY_SOURCES)} zlib library sources", flush=True)
    for name in LIBRARY_SOURCES:
        source = source_dir / name
        if not source.is_file():
            raise RuntimeError(f"missing zlib source file: {source}")
        object_file = object_dir / f"{Path(name).stem}{object_suffix}"
        compile_source(rcc, source_dir, source, object_file, macros)
        library_objects.append(object_file)

    test_objects = {}
    print(f"compiling  {len(TEST_PROGRAMS)} upstream test programs", flush=True)
    for name in TEST_PROGRAMS:
        source = source_dir / "test" / f"{name}.c"
        if not source.is_file():
            raise RuntimeError(f"missing zlib test source file: {source}")
        object_file = test_object_dir / f"{name}{object_suffix}"
        compile_source(rcc, source_dir, source, object_file, macros)
        test_objects[name] = object_file

    executables = {}
    print("linking    example, minigzip, infcover", flush=True)
    for name in TEST_PROGRAMS:
        executable = build_dir / f"{name}{executable_suffix}"
        command = [
            str(rcc),
            str(test_objects[name]),
            *(str(path) for path in library_objects),
            "-o",
            str(executable),
        ]
        completed = lib.run_streamed(command)
        if completed.returncode != 0:
            raise RuntimeError(
                f"rcc failed to link {name} (exit code {completed.returncode})"
            )
        if not executable.is_file():
            raise RuntimeError(
                f"rcc reported success but did not create {executable.name}"
            )
        executables[name] = executable

    print(f"zlib build time: {time.monotonic() - started:.2f} s", flush=True)
    return executables


def run_program(
    command: list[str],
    *,
    cwd: Path,
    timeout: float,
    description: str,
) -> subprocess.CompletedProcess[str]:
    try:
        return lib.run_streamed(command, cwd=cwd, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise RuntimeError(
            f"{description} timed out after {timeout:g} seconds"
        ) from None


def run_example(
    example: Path, run_dir: Path, version: str, timeout: float
) -> None:
    output_file = run_dir / "example-output.gz"
    output_file.unlink(missing_ok=True)
    print(
        "testing    example (compress, gzip file I/O, deflate/inflate)",
        flush=True,
    )
    started = time.monotonic()
    completed = run_program(
        [str(example), str(output_file)],
        cwd=run_dir,
        timeout=timeout,
        description="zlib example test",
    )
    elapsed = time.monotonic() - started
    if completed.returncode != 0:
        raise RuntimeError(
            f"zlib example test failed with exit code {completed.returncode} "
            f"({elapsed:.2f} s elapsed)"
        )
    version_line = f"zlib version {version} ="
    if version_line not in completed.stdout:
        raise RuntimeError(
            f"zlib example exited successfully but did not report '{version_line}'"
        )
    if not output_file.is_file():
        raise RuntimeError("zlib example did not create its gzip test file")
    print(f"example test time: {elapsed:.2f} s", flush=True)


def run_minigzip_pipeline(minigzip: Path, timeout: float) -> None:
    original = b"hello world\n"
    print("testing    minigzip stdin/stdout pipe roundtrip", flush=True)
    print(
        "$ echo hello world | "
        f"{lib.format_command([str(minigzip)])} | "
        f"{lib.format_command([str(minigzip), '-d'])}",
        flush=True,
    )
    started = time.monotonic()
    try:
        compressed = subprocess.run(
            [str(minigzip)],
            input=original,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
        if compressed.returncode != 0 or compressed.stderr:
            detail = compressed.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(
                f"minigzip compression failed with exit code {compressed.returncode}"
                + (f": {detail}" if detail else "")
            )
        if not compressed.stdout.startswith(b"\x1f\x8b"):
            raise RuntimeError("minigzip compression did not emit a gzip stream")
        restored = subprocess.run(
            [str(minigzip), "-d"],
            input=compressed.stdout,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise RuntimeError(
            f"minigzip pipe roundtrip timed out after {timeout:g} seconds"
        ) from None
    if restored.returncode != 0 or restored.stderr:
        detail = restored.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(
            f"minigzip decompression failed with exit code {restored.returncode}"
            + (f": {detail}" if detail else "")
        )
    if restored.stdout != original:
        raise RuntimeError("minigzip pipe roundtrip changed the input data")
    elapsed = time.monotonic() - started
    print(
        f"           {len(original)} bytes -> {len(compressed.stdout)} gzip bytes "
        f"-> {len(restored.stdout)} bytes (identical)",
        flush=True,
    )
    print(f"minigzip pipe time: {elapsed:.2f} s", flush=True)


def run_minigzip_file(minigzip: Path, run_dir: Path, timeout: float) -> None:
    original_file = run_dir / "minigzip-roundtrip.bin"
    gzip_file = run_dir / "minigzip-roundtrip.bin.gz"
    payload = bytes(range(256)) * 64 + b"zlib upstream minigzip roundtrip\n"
    gzip_file.unlink(missing_ok=True)
    original_file.write_bytes(payload)
    print("testing    minigzip binary file roundtrip", flush=True)
    started = time.monotonic()
    compressed = run_program(
        [str(minigzip), str(original_file)],
        cwd=run_dir,
        timeout=timeout,
        description="minigzip file compression",
    )
    if compressed.returncode != 0:
        raise RuntimeError(
            f"minigzip file compression failed with exit code {compressed.returncode}"
        )
    if not gzip_file.is_file():
        raise RuntimeError("minigzip did not create the compressed file")
    if gzip_file.read_bytes()[:2] != b"\x1f\x8b":
        raise RuntimeError("minigzip file compression did not emit gzip data")
    if original_file.exists():
        raise RuntimeError("minigzip file compression left the input file in place")
    restored = run_program(
        [str(minigzip), "-d", str(gzip_file)],
        cwd=run_dir,
        timeout=timeout,
        description="minigzip file decompression",
    )
    if restored.returncode != 0:
        raise RuntimeError(
            f"minigzip file decompression failed with exit code {restored.returncode}"
        )
    if gzip_file.exists():
        raise RuntimeError("minigzip file decompression left the gzip file in place")
    if not original_file.is_file():
        raise RuntimeError("minigzip did not restore the decompressed file")
    if original_file.read_bytes() != payload:
        raise RuntimeError("minigzip file roundtrip changed the input data")
    elapsed = time.monotonic() - started
    print(
        f"           {len(payload)} bytes compressed and restored byte-for-byte",
        flush=True,
    )
    print(f"minigzip file time: {elapsed:.2f} s", flush=True)


def run_infcover(infcover: Path, run_dir: Path, timeout: float) -> None:
    print(
        "testing    infcover (upstream inflate coverage assertions)",
        flush=True,
    )
    started = time.monotonic()
    completed = run_program(
        [str(infcover)],
        cwd=run_dir,
        timeout=timeout,
        description="zlib infcover test",
    )
    elapsed = time.monotonic() - started
    if completed.returncode != 0:
        raise RuntimeError(
            f"zlib infcover test failed with exit code {completed.returncode} "
            f"({elapsed:.2f} s elapsed)"
        )
    markers = (
        "inflate init",
        "inflate built-in memory routines",
        "inflate_table not enough errors",
        "copy direct from output",
    )
    missing = [marker for marker in markers if marker not in completed.stdout]
    if missing:
        raise RuntimeError(
            "zlib infcover exited successfully but did not complete its tests; "
            "missing: "
            + ", ".join(missing)
        )
    print(f"infcover test time: {elapsed:.2f} s", flush=True)


def run_test_programs(
    executables: dict[str, Path],
    run_dir: Path,
    version: str,
    timeout: float,
) -> None:
    run_dir.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    run_example(executables["example"], run_dir, version, timeout)
    run_minigzip_pipeline(executables["minigzip"], timeout)
    run_minigzip_file(executables["minigzip"], run_dir, timeout)
    run_infcover(executables["infcover"], run_dir, timeout)
    print(f"zlib test time: {time.monotonic() - started:.2f} s", flush=True)


def register_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--zlib-version",
        default=DEFAULT_VERSION,
        choices=sorted(RELEASES),
        metavar="VERSION",
        help=f"zlib release to test (default: {DEFAULT_VERSION})",
    )


def run_suite(
    repo_root: Path,
    rcc: Path,
    work_dir: Path,
    args: argparse.Namespace,
) -> None:
    """Compile and run zlib using an already resolved rcc and work directory."""
    del repo_root  # The suite does not need repository paths after rcc is resolved.
    if args.timeout <= 0:
        raise RuntimeError("--timeout must be greater than zero")
    version = args.zlib_version
    release = RELEASES.get(version)
    if release is None:
        raise RuntimeError(f"unsupported zlib version: {version}")
    platform = lib.host_platform()
    started = time.monotonic()

    downloads = work_dir / "downloads"
    archive = downloads / f"zlib-{version}.tar.gz"
    source_dir = work_dir / f"zlib-{version}"
    lib.download_verified(release.source_url, archive, release.source_sha256)
    lib.ensure_extracted(archive, work_dir, source_dir, REQUIRED_FILES)
    verify_source_version(source_dir, version)

    build_dir = work_dir / "build"
    executables = build_zlib(rcc, source_dir, build_dir, platform, version)
    run_test_programs(executables, build_dir / "run", version, args.timeout)

    print(
        f"\nPASS: zlib {version} built with rcc and passed the upstream "
        "example, minigzip, and infcover tests."
    )
    print(f"zlib total time: {time.monotonic() - started:.2f} s", flush=True)


def run(args: argparse.Namespace) -> int:
    if args.timeout <= 0:
        raise RuntimeError("--timeout must be greater than zero")
    if args.zlib_version not in RELEASES:
        raise RuntimeError(f"unsupported zlib version: {args.zlib_version}")

    started = time.monotonic()
    repo_root = lib.repo_root()
    work_dir = (
        Path(args.work_dir).expanduser()
        if args.work_dir is not None
        else repo_root / "target" / "oss_test" / "zlib"
    )
    work_dir = lib.prepare_work_dir(repo_root, work_dir, clean=args.clean)

    print(f"rcc zlib validation: zlib {args.zlib_version}")
    print(f"repository {repo_root}")
    print(f"work dir   {work_dir}")
    rcc = lib.resolve_rcc(repo_root, args.rcc)
    print(f"rcc        {lib.describe_rcc(rcc)}")
    run_suite(repo_root, rcc, work_dir, args)
    print(f"Total time: {time.monotonic() - started:.2f} s", flush=True)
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
        help="cache and build directory (default: <repo>/target/oss_test/zlib)",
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
        help="timeout for each zlib test program (default: 600)",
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
