#!/usr/bin/env python3
"""Shared helpers for rcc ecosystem test suites.

This module intentionally uses only the Python standard library. Suites use it
for reproducible downloads, archive extraction, streamed command output,
building rcc, and work-directory management.
"""

from __future__ import annotations

import hashlib
import os
import shlex
import shutil
import subprocess
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path


DOWNLOAD_ATTEMPTS = 3
DOWNLOAD_TIMEOUT = 60
DOWNLOAD_USER_AGENT = "rcc-oss-test"


def repo_root() -> Path:
    """Return the rcc checkout root."""
    return Path(__file__).resolve().parents[1]


def host_platform() -> str:
    """Return the supported host platform name: ``windows`` or ``linux``."""
    if sys.platform.startswith("win"):
        return "windows"
    if sys.platform.startswith("linux"):
        return "linux"
    raise RuntimeError(
        f"unsupported host platform {sys.platform!r}; rcc supports Windows and Linux"
    )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def github_archive_url(owner: str, repository: str, ref: str) -> str:
    """Return the source archive URL for a GitHub tag, branch, or commit."""
    return f"https://github.com/{owner}/{repository}/archive/{ref}.tar.gz"


def download_github_archive(
    owner: str,
    repository: str,
    ref: str,
    destination: Path,
    expected_sha256: str,
) -> None:
    """Download and verify a GitHub source archive.

    Callers should pin a tag or commit and the archive's SHA-256. GitHub does
    not promise that auto-generated source archives remain byte-stable forever,
    so a checksum change is a deliberate update to the suite's release table.
    """
    download_verified(
        github_archive_url(owner, repository, ref), destination, expected_sha256
    )


def download_verified(
    url: str,
    destination: Path,
    expected_sha256: str,
    *,
    attempts: int = DOWNLOAD_ATTEMPTS,
    timeout: float = DOWNLOAD_TIMEOUT,
) -> None:
    """Download ``url`` to ``destination``, reusing a verified cached file."""
    if attempts < 1:
        raise ValueError("download attempts must be at least 1")
    if destination.is_file():
        if sha256_file(destination) == expected_sha256:
            print(f"cached     {destination.name} (SHA-256 verified)")
            return
        print(f"cached     {destination.name} has a bad checksum; downloading again")
        destination.unlink()

    destination.parent.mkdir(parents=True, exist_ok=True)
    partial = destination.with_name(destination.name + ".part")
    last_error: Exception | None = None
    for attempt in range(1, attempts + 1):
        partial.unlink(missing_ok=True)
        if attempt > 1:
            print(f"retrying download ({attempt}/{attempts})")
        try:
            request = urllib.request.Request(
                url, headers={"User-Agent": DOWNLOAD_USER_AGENT}
            )
            with urllib.request.urlopen(request, timeout=timeout) as response:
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
            if attempt < attempts:
                time.sleep(attempt)
    raise RuntimeError(f"failed to download {url}: {last_error}")


def extract_archive(archive: Path, destination: Path) -> None:
    """Safely extract a gzipped tar archive into ``destination``."""
    with tarfile.open(archive, "r:gz") as tar:
        if hasattr(tarfile, "data_filter"):
            tar.extractall(destination, filter="data")
            return
        root = destination.resolve()
        for member in tar.getmembers():
            target = (destination / member.name).resolve()
            if root not in target.parents and target != root:
                raise RuntimeError(
                    f"archive member escapes the work directory: {member.name}"
                )
            if not (member.isfile() or member.isdir()):
                raise RuntimeError(f"unsupported archive member: {member.name}")
        tar.extractall(destination)


def ensure_extracted(
    archive: Path, work_dir: Path, target_dir: Path, required_files: tuple[str, ...]
) -> None:
    """Extract ``archive`` unless a complete cached extraction exists."""
    if target_dir.is_dir() and all(
        (target_dir / name).is_file() for name in required_files
    ):
        print(f"using      {target_dir.name}")
        return
    if target_dir.exists():
        if target_dir.is_dir():
            shutil.rmtree(target_dir)
        else:
            target_dir.unlink()
    print(f"extracting {archive.name}")
    extract_archive(archive, work_dir)
    missing = [
        name for name in required_files if not (target_dir / name).is_file()
    ]
    if missing:
        raise RuntimeError(
            f"{archive.name} did not provide the expected files in {target_dir.name}: "
            + ", ".join(missing)
        )


def prepare_work_dir(repo_root: Path, work_dir: Path, *, clean: bool) -> Path:
    """Validate, optionally clean, and create a suite work directory."""
    repo_root = repo_root.resolve()
    work_dir = work_dir.resolve()
    home = Path.home().resolve()
    if repo_root.is_relative_to(work_dir) or home.is_relative_to(work_dir):
        raise RuntimeError(
            f"refusing to use {work_dir} as the work directory: it contains the "
            "repository or the home directory"
        )
    if clean:
        if work_dir.exists():
            print(f"cleaning   {work_dir}")
            shutil.rmtree(work_dir)
        else:
            print(f"cleaning   {work_dir} (does not exist yet)")
    work_dir.mkdir(parents=True, exist_ok=True)
    return work_dir


def build_rcc(repo_root: Path) -> Path:
    """Build the current rcc checkout and return the release executable."""
    print("building   rcc (cargo build --release --locked)", flush=True)
    started = time.monotonic()
    try:
        completed = run_streamed(
            ["cargo", "build", "--release", "--locked"], cwd=repo_root
        )
    except FileNotFoundError as error:
        raise RuntimeError(
            "cargo was not found on PATH; install Rust or pass --rcc PATH"
        ) from error
    if completed.returncode != 0:
        raise subprocess.CalledProcessError(completed.returncode, completed.args)
    print(f"rcc build time: {time.monotonic() - started:.2f} s", flush=True)
    executable = repo_root / "target" / "release" / (
        "rcc.exe" if os.name == "nt" else "rcc"
    )
    if not executable.is_file():
        raise RuntimeError(f"cargo finished without creating {executable}")
    return executable


def resolve_rcc(repo_root: Path, explicit: str | None) -> Path:
    """Return an explicit rcc executable or build the current checkout."""
    if explicit is None:
        return build_rcc(repo_root)
    executable = Path(explicit).expanduser().resolve()
    if not executable.is_file():
        raise RuntimeError(f"rcc executable not found: {executable}")
    return executable


def run_command(
    command: list[str], cwd: Path | None = None
) -> subprocess.CompletedProcess[str]:
    """Run a command while capturing stdout and stderr together."""
    return subprocess.run(
        command,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )


def format_command(command: list[str]) -> str:
    """Format a command line for display on the host platform."""
    if os.name == "nt":
        return subprocess.list2cmdline(command)
    return shlex.join(command)


def run_streamed(
    command: list[str],
    cwd: Path | None = None,
    *,
    timeout: float | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run a command, streaming combined stdout/stderr to stdout as it arrives.

    The complete output is still returned in ``CompletedProcess.stdout`` so
    callers can validate success markers without writing a log file.
    """
    print(f"$ {format_command(command)}", flush=True)
    process = subprocess.Popen(
        command,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        bufsize=1,
    )
    chunks: list[str] = []

    def consume_output() -> None:
        assert process.stdout is not None
        for line in process.stdout:
            chunks.append(line)
            sys.stdout.write(line)
            sys.stdout.flush()

    reader = threading.Thread(target=consume_output, name="oss-test-output")
    reader.start()
    try:
        returncode = process.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        process.kill()
        returncode = process.wait()
        reader.join()
        if process.stdout is not None:
            process.stdout.close()
        if chunks and not chunks[-1].endswith("\n"):
            sys.stdout.write("\n")
            sys.stdout.flush()
        raise subprocess.TimeoutExpired(
            command, timeout, output="".join(chunks)
        ) from None
    reader.join()
    if process.stdout is not None:
        process.stdout.close()
    if chunks and not chunks[-1].endswith("\n"):
        sys.stdout.write("\n")
        sys.stdout.flush()
    return subprocess.CompletedProcess(
        command, returncode, "".join(chunks), None
    )


def describe_rcc(rcc: Path) -> str:
    """Return the first line reported by ``rcc --version``."""
    completed = run_command([str(rcc), "--version"])
    lines = completed.stdout.strip().splitlines()
    if completed.returncode != 0:
        raise RuntimeError(f"failed to run {rcc} --version:\n{completed.stdout}")
    return lines[0] if lines else "unknown version"
