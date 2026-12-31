from __future__ import annotations

import subprocess
import sys
import unittest

from oss_test import lib


class CommandLineTests(unittest.TestCase):
    def test_list_command_works_through_module_and_script_entry_points(self) -> None:
        root = lib.repo_root()
        commands = [
            [sys.executable, "-m", "oss_test", "--list"],
            [sys.executable, str(root / "oss_test" / "run.py"), "--list"],
        ]
        for command in commands:
            completed = subprocess.run(
                command,
                cwd=root,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            self.assertEqual(completed.returncode, 0, completed.stdout)
            self.assertIn("lua", completed.stdout)
            self.assertIn("zlib", completed.stdout)


if __name__ == "__main__":
    unittest.main()
