import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).parents[1] / "provider-names.sh"


class ProviderNames(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.crates = Path(tmp.name) / "crates"
        self.write("a/src/lib.rs", "pub fn run() {}\n")

    def write(self, name, text):
        path = self.crates / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def check(self, *names):
        return subprocess.run([SCRIPT, self.crates, *names], capture_output=True, text=True, check=False)

    def test_passes_without_a_name_and_fails_with_one_in_any_form(self):
        self.assertEqual(self.check("nimbus", "acme").returncode, 0)
        for text in ('"nimbus"', "struct NimbusRunner;", "fn use_nimbus_vm() {}", "NIMBUS_SIZE"):
            self.write("b/src/deep/run.rs", f"\n{text}\n")
            for names in (["nimbus", "acme"], ["acme", "nimbus"]):
                result = self.check(*names)
                self.assertEqual(result.returncode, 1, text)
                self.assertIn("b/src/deep/run.rs:2:", result.stdout)

    def test_reads_settings_and_prompts_beside_the_code(self):
        self.write("a/needs/machine.toml", 'path = "nimbus"\n')
        self.assertEqual(self.check("nimbus").returncode, 1)

    def test_leaves_test_files_out(self):
        for name in ("a/src/tests.rs", "a/src/base_tests.rs", "a/src/tests/run.rs", "a/tests/cli/run.rs"):
            self.write(name, '"nimbus"\n')
        self.assertEqual(self.check("nimbus").returncode, 0)

    @unittest.skipIf(os.geteuid() == 0, "root reads every file")
    def test_fails_when_a_file_cannot_be_read(self):
        path = self.write("a/src/locked.rs", '"nimbus"\n')
        path.chmod(0)
        self.addCleanup(path.chmod, 0o644)
        result = self.check("nimbus")
        self.assertEqual(result.returncode, 2)
        self.assertIn("could not read", result.stderr)

    def test_fails_without_rust_or_without_a_name(self):
        self.assertEqual(self.check().returncode, 2)
        (self.crates / "a/src/lib.rs").unlink()
        self.assertEqual(self.check("nimbus").returncode, 2)


if __name__ == "__main__":
    unittest.main()
