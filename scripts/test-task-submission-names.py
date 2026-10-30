#!/usr/bin/env python3
"""The naming guard scans this checkout without traversing nested Git checkouts."""

import contextlib
import importlib.util
import io
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "naming", Path(__file__).with_name("check-task-submission-names.py")
)
naming = importlib.util.module_from_spec(spec)
spec.loader.exec_module(naming)


class CheckoutScopeTests(unittest.TestCase):
    def test_nested_worktrees_and_repositories_are_pruned(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for relative, directory in [(".claude/worktrees/review", False), ("vendor/repo", True),
                                        ("crates/sbgh-daemon/src/nested", False)]:
                nested = root / relative
                nested.mkdir(parents=True)
                marker = nested / ".git"
                if directory:
                    marker.mkdir()
                else:
                    marker.write_text("gitdir: /elsewhere/worktrees/review\n")
                (nested / "bad.rs").write_text("BenchmarkGroup; NewJob {}")
            original = naming.ROOT
            naming.ROOT = root
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(naming.main(), 0)
                # Ordinary hidden directories still belong to this checkout.
                local = root / ".local"
                local.mkdir()
                (local / "bad.rs").write_text("BenchmarkGroup")
                with contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(naming.main(), 1)
            finally:
                naming.ROOT = original


if __name__ == "__main__":
    unittest.main()
