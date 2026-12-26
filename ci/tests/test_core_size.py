import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).parents[1] / "core-size.sh"


class CoreSize(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.crate = Path(tmp.name) / "crate"
        (self.crate / "src").mkdir(parents=True)

    def write(self, name, text):
        path = self.crate / "src" / name
        path.write_text(text)
        return path

    def size(self, limit):
        return subprocess.run([SCRIPT, self.crate, str(limit)], capture_output=True, text=True, check=False)

    def lock(self, path):
        mode = path.stat().st_mode
        path.chmod(0)
        self.addCleanup(path.chmod, mode)

    def test_passes_at_the_limit_and_fails_one_line_over(self):
        self.write("a.rs", "a\n\nb\n")
        self.write("notes.md", "not Rust\n")
        self.assertEqual(self.size(3).returncode, 0)
        over = self.size(2)
        self.assertEqual(over.returncode, 1)
        self.assertIn("3 lines of Rust, limit 2", over.stdout)

    def test_counts_a_last_line_without_a_newline_in_every_file(self):
        self.write("a.rs", "a\nb")
        self.write("b.rs", "c\nd")
        over = self.size(3)
        self.assertEqual(over.returncode, 1)
        self.assertIn("4 lines of Rust", over.stdout)
        self.assertEqual(self.size(4).returncode, 0)

    @unittest.skipIf(os.geteuid() == 0, "root reads every file")
    def test_fails_when_a_file_cannot_be_read(self):
        self.write("a.rs", "a\n")
        self.lock(self.write("b.rs", "b\n" * 9))
        self.write("c.rs", "c\n")
        result = self.size(5)
        self.assertEqual(result.returncode, 2)
        self.assertIn("could not read", result.stderr)

    @unittest.skipIf(os.geteuid() == 0, "root reads every folder")
    def test_fails_when_a_folder_cannot_be_read(self):
        self.write("a.rs", "a\n")
        folder = self.crate / "src" / "deep"
        folder.mkdir()
        (folder / "b.rs").write_text("b\n" * 9)
        self.lock(folder)
        result = self.size(5)
        self.assertEqual(result.returncode, 2)
        self.assertIn("could not read", result.stderr)

    def test_fails_when_there_is_no_rust(self):
        self.assertEqual(self.size(5).returncode, 2)


if __name__ == "__main__":
    unittest.main()
