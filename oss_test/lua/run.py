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
import hashlib
import os
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path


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
DOWNLOAD_ATTEMPTS = 3
WINDOWS_TEST_NOTE = (
    "native Windows: files.lua skipped by the harness because it depends on POSIX /dev devices"
)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download_verified(url: str, destination: Path, expected_sha256: str) -> None:
    if destination.is_file():
        if sha256_file(destination) == expected_sha256:
            print(f"cached     {destination.name} (SHA-256 verified)")
            return
        print(f"cached     {destination.name} has a bad checksum; downloading again")
        destination.unlink()

    destination.parent.mkdir(parents=True, exist_ok=True)
    partial = destination.with_name(destination.name + ".part")
    last_error: Exception | None = None
    for attempt in range(1, DOWNLOAD_ATTEMPTS + 1):
        partial.unlink(missing_ok=True)
        if attempt > 1:
            print(f"retrying download ({attempt}/{DOWNLOAD_ATTEMPTS})")
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "rcc-oss-test"})
            with urllib.request.urlopen(request, timeout=60) as response:
                with partial.open("wb") as output:
                    shutil.copyfileobj(response, output, length=1024 * 1024)
            actual = sha256_file(partial)
            if actual != expected_sha256:
                partial.unlink(missing_ok=True)
                raise RuntimeError(
                    f"SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
                )
            partial.replace(destination)
            print(f"downloaded {destination.name} (SHA-256 verified)")
            return
        except RuntimeError:
            raise
        except (OSError, urllib.error.URLError) as error:
            last_error = error
            partial.unlink(missing_ok=True)
            if attempt < DOWNLOAD_ATTEMPTS:
                time.sleep(attempt)
    raise RuntimeError(f"failed to download {url}: {last_error}")


def extract_archive(archive: Path, destination: Path) -> None:
    with tarfile.open(archive, "r:gz") as tar:
        if hasattr(tarfile, "data_filter"):
            tar.extractall(destination, filter="data")
            return
        root = destination.resolve()
        for member in tar.getmembers():
            target = (destination / member.name).resolve()
            if root not in target.parents and target != root:
                raise RuntimeError(f"archive member escapes the work directory: {member.name}")
            if not (member.isfile() or member.isdir()):
                raise RuntimeError(f"unsupported archive member: {member.name}")
        tar.extractall(destination)


def ensure_extracted(
    archive: Path, work_dir: Path, target_dir: Path, required_files: tuple[str, ...]
) -> None:
    if target_dir.is_dir() and all((target_dir / name).is_file() for name in required_files):
        print(f"using      {target_dir.name}")
        return
    if target_dir.exists():
        if target_dir.is_dir():
            shutil.rmtree(target_dir)
        else:
            target_dir.unlink()
    print(f"extracting {archive.name}")
    extract_archive(archive, work_dir)
    missing = [name for name in required_files if not (target_dir / name).is_file()]
    if missing:
        raise RuntimeError(
            f"{archive.name} did not provide the expected files in {target_dir.name}: "
            + ", ".join(missing)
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


def build_rcc(repo_root: Path) -> Path:
    print("building   rcc (cargo build --release --locked)", flush=True)
    try:
        subprocess.run(
            ["cargo", "build", "--release", "--locked"], cwd=repo_root, check=True
        )
    except FileNotFoundError as error:
        raise RuntimeError(
            "cargo was not found on PATH; install Rust or pass --rcc PATH"
        ) from error
    executable = repo_root / "target" / "release" / ("rcc.exe" if os.name == "nt" else "rcc")
    if not executable.is_file():
        raise RuntimeError(f"cargo finished without creating {executable}")
    return executable


def resolve_rcc(repo_root: Path, explicit: str | None) -> Path:
    if explicit is None:
        return build_rcc(repo_root)
    executable = Path(explicit).expanduser().resolve()
    if not executable.is_file():
        raise RuntimeError(f"rcc executable not found: {executable}")
    return executable


def run_command(
    command: list[str], cwd: Path | None = None
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        command,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )


def save_log(path: Path, command: list[str], output: str, note: str | None = None) -> None:
    command_line = subprocess.list2cmdline(command)
    header = f"$ {command_line}\n"
    if note is not None:
        header += f"# {note}\n"
    with path.open("w", encoding="utf-8", newline="\n") as log:
        log.write(f"{header}\n{output}")


def print_output_tail(output: str, lines: int) -> None:
    for line in output.splitlines()[-lines:]:
        if len(line) > 240:
            line = line[:120] + " ... " + line[-120:]
        print(f"  {line}")


def describe_rcc(rcc: Path) -> str:
    completed = run_command([str(rcc), "--version"])
    lines = completed.stdout.strip().splitlines()
    if completed.returncode != 0:
        raise RuntimeError(f"failed to run {rcc} --version:\n{completed.stdout}")
    return lines[0] if lines else "unknown version"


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
    completed = run_command(command)
    save_log(log_path, command, completed.stdout)
    if completed.returncode != 0:
        print_output_tail(completed.stdout, 80)
        raise RuntimeError(
            f"rcc failed to build Lua (exit code {completed.returncode}); "
            f"full build log: {log_path}"
        )
    if not executable.is_file():
        raise RuntimeError(f"rcc reported success but did not create {executable}")
    return executable


def check_lua_version(lua: Path, version: str) -> None:
    completed = run_command([str(lua), "-v"])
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
        save_log(log_path, command, output, note)
        print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite timed out after {timeout:g} seconds; log: {log_path}"
        ) from None
    output = completed.stdout
    save_log(log_path, command, output, note)
    if completed.returncode != 0:
        print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite failed with exit code {completed.returncode}; "
            f"full log: {log_path}"
        )
    if SUCCESS_MARKER not in output:
        print_output_tail(output, 80)
        raise RuntimeError(
            f"Lua basic test suite exited successfully but did not print "
            f"'{SUCCESS_MARKER}'; full log: {log_path}"
        )
    print(f"           {SUCCESS_MARKER}")
    print(f"log        {log_path}")


def run(args: argparse.Namespace) -> int:
    if args.timeout <= 0:
        raise RuntimeError("--timeout must be greater than zero")

    repo_root = Path(__file__).resolve().parents[2]
    release = RELEASES[args.lua_version]
    version = args.lua_version
    work_dir = (
        Path(args.work_dir).expanduser()
        if args.work_dir is not None
        else repo_root / "target" / "oss_test" / "lua"
    )
    work_dir = work_dir.resolve()
    home = Path.home().resolve()
    if repo_root.is_relative_to(work_dir) or home.is_relative_to(work_dir):
        raise RuntimeError(
            f"refusing to use {work_dir} as the work directory: it contains the "
            "repository or the home directory"
        )
    if args.clean:
        if work_dir.exists():
            print(f"cleaning   {work_dir}")
            shutil.rmtree(work_dir)
        else:
            print(f"cleaning   {work_dir} (does not exist yet)")
    work_dir.mkdir(parents=True, exist_ok=True)

    platform = (
        "windows"
        if sys.platform.startswith("win")
        else "linux"
        if sys.platform.startswith("linux")
        else None
    )
    if platform is None:
        raise RuntimeError(
            f"unsupported host platform {sys.platform!r}; rcc supports Windows and Linux"
        )

    print(f"rcc Lua validation: Lua {version}")
    print(f"repository {repo_root}")
    print(f"work dir   {work_dir}")

    downloads = work_dir / "downloads"
    source_archive = downloads / f"lua-{version}.tar.gz"
    tests_archive = downloads / f"lua-{version}-tests.tar.gz"
    source_dir = work_dir / f"lua-{version}"
    tests_dir = work_dir / f"lua-{version}-tests"
    build_dir = work_dir / "build"
    log_dir = work_dir / "logs"
    build_dir.mkdir(exist_ok=True)
    log_dir.mkdir(exist_ok=True)

    download_verified(release.source_url, source_archive, release.source_sha256)
    download_verified(release.tests_url, tests_archive, release.tests_sha256)
    ensure_extracted(
        source_archive,
        work_dir,
        source_dir,
        ("src/lua.c", "src/lapi.c", "src/luaconf.h"),
    )
    ensure_extracted(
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

    rcc = resolve_rcc(repo_root, args.rcc)
    print(f"rcc        {describe_rcc(rcc)}")

    lua = build_lua(rcc, source_dir, build_dir, log_dir / "lua-build.log", platform)
    check_lua_version(lua, version)
    run_test_suite(
        lua, test_dir, log_dir / "basic-tests.log", args.timeout, test_note
    )

    skipped = " (files.lua skipped on Windows)" if platform == "windows" else ""
    print(
        f"\nPASS: Lua {version} built with rcc and passed the upstream basic test suite{skipped}."
    )
    return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--lua-version",
        default=DEFAULT_VERSION,
        choices=sorted(RELEASES),
        metavar="VERSION",
        help=f"Lua release to test (default: {DEFAULT_VERSION})",
    )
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
