from __future__ import annotations

import argparse
import unittest

from oss_test.zlib import run as zlib_run


class ZlibSuiteTests(unittest.TestCase):
    def test_default_release_pins_official_archive_and_checksum(self) -> None:
        self.assertEqual(zlib_run.DEFAULT_VERSION, "1.4")
        release = zlib_run.RELEASES["1.4"]
        self.assertEqual(release.source_url, "https://zlib.net/zlib-1.4.tar.gz")
        self.assertEqual(
            release.source_sha256,
            "02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584",
        )

    def test_library_sources_match_upstream_static_library(self) -> None:
        self.assertEqual(
            zlib_run.LIBRARY_SOURCES,
            (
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
            ),
        )
        self.assertEqual(len(set(zlib_run.LIBRARY_SOURCES)), 15)
        self.assertEqual(
            zlib_run.TEST_PROGRAMS, ("example", "minigzip", "infcover")
        )

    def test_version_option_defaults_to_pinned_release(self) -> None:
        parser = argparse.ArgumentParser()
        zlib_run.register_arguments(parser)
        args = parser.parse_args([])
        self.assertEqual(args.zlib_version, zlib_run.DEFAULT_VERSION)

    def test_configure_macros_enable_unistd_on_linux(self) -> None:
        self.assertEqual(
            zlib_run.configure_macros("linux"), ("HAVE_UNISTD_H=1",)
        )
        self.assertEqual(zlib_run.configure_macros("windows"), ())


if __name__ == "__main__":
    unittest.main()
