from __future__ import annotations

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


if __name__ == "__main__":
    unittest.main()
