from __future__ import annotations

import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from oss_test import lib


class LibraryTests(unittest.TestCase):
    def test_github_archive_url(self) -> None:
        self.assertEqual(
            lib.github_archive_url("owner", "project", "v1.2.3"),
            "https://github.com/owner/project/archive/v1.2.3.tar.gz",
        )

    def test_download_verified_reuses_cached_file(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / "archive.tar.gz"
            archive.write_bytes(b"already verified")
            digest = lib.sha256_file(archive)
            # The URL is deliberately unreachable: a matching cache must not
            # trigger a network request.
            lib.download_verified(
                "https://example.invalid/unreachable.tar.gz",
                archive,
                digest,
                attempts=1,
            )
            self.assertEqual(archive.read_bytes(), b"already verified")

    def test_prepare_work_dir_rejects_directory_containing_repository(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            repository = root / "repo"
            repository.mkdir()
            with self.assertRaises(RuntimeError):
                lib.prepare_work_dir(repository, root, clean=False)

    def test_prepare_work_dir_creates_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            repository = Path(temporary) / "repo"
            repository.mkdir()
            work_dir = repository / "target" / "oss_test"
            prepared = lib.prepare_work_dir(repository, work_dir, clean=False)
            self.assertEqual(prepared, work_dir.resolve())
            self.assertTrue(prepared.is_dir())

    def test_run_streamed_prints_and_captures_combined_output(self) -> None:
        script = (
            "import sys; print('stdout line'); "
            "print('stderr line', file=sys.stderr)"
        )
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            completed = lib.run_streamed([sys.executable, "-c", script])
        self.assertEqual(completed.returncode, 0)
        self.assertIn("stdout line", completed.stdout)
        self.assertIn("stderr line", completed.stdout)
        self.assertIn("stdout line", printed.getvalue())
        self.assertIn("stderr line", printed.getvalue())

    def test_run_streamed_preserves_failure_status(self) -> None:
        script = (
            "import sys; print('before failure'); "
            "print('diagnostic', file=sys.stderr); raise SystemExit(7)"
        )
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            completed = lib.run_streamed([sys.executable, "-c", script])
        self.assertEqual(completed.returncode, 7)
        self.assertIn("before failure", completed.stdout)
        self.assertIn("diagnostic", completed.stdout)
        self.assertIn("diagnostic", printed.getvalue())

    def test_run_streamed_supports_timeout(self) -> None:
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            with self.assertRaises(subprocess.TimeoutExpired):
                lib.run_streamed(
                    [sys.executable, "-c", "import time; time.sleep(5)"],
                    timeout=0.2,
                )


if __name__ == "__main__":
    unittest.main()
