import re
import subprocess
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).parents[2]
WORKFLOWS = sorted((ROOT / ".github/workflows").glob("*.y*ml"))
CONFIG = Path(".gatekeeper/config.toml")
LINE = re.compile(r"( *(?:- +)?)(?:([\w-]+):(?: +|$))?(.*)")
VALUE = re.compile(
    r"""(?:[|>][+-]?|\{\}|\[[\w ,.'*/-]*\]|"[^"\\]*"|'[^']*'|[\w$./](?:(?!:\s|:$|\s\#).)*)?\s*(?:(?<=\s)\#.*)?"""
)
PINNED = re.compile(r"(\./\S+|[\w.-]+(/[\w.-]+)+@[0-9a-f]{40} # \S.*)")
ONE_SYSTEM = re.compile(
    r"\btarget_(abi|arch|endian|env|family|feature|has_atomic\w*|os|pointer_width|vendor)\b"
    r"|\bconsts\b|\barch::|\bis_\w+_feature_detected\b"
)
STEP = "- name: leave rust/mutants to the Linux half\n"
MAC = "        if: runner.os == 'macOS'\n"


# The standard library reads no YAML, so only plain block style is accepted: any line that could hide a `uses` from this
# reader (flow mappings, quoted or explicit keys, tags, anchors, escapes, open quotes) is itself refused.
def read(text):
    used, unread, block = [], [], None
    for line in text.splitlines():
        indent = len(line) - len(line.lstrip(" "))
        if not line.strip() or (block is not None and indent > block):
            continue
        block = None
        if line[indent] == "#":
            continue
        lead, key, value = LINE.fullmatch(line).groups()
        if not VALUE.fullmatch(value) or not (key or "-" in lead):
            unread.append(line.strip())
        elif key == "uses":
            used.append(value)
        if value[:1] in ("|", ">"):
            block = len(lead) if key else indent
    return used, unread


def movable(text):
    used, unread = read(text)
    return unread + [action for action in used if not PINNED.fullmatch(action)]


class Pins(unittest.TestCase):
    def test_every_action_is_a_local_path_or_a_full_commit(self):
        self.assertTrue(WORKFLOWS)
        for path in WORKFLOWS:
            with self.subTest(path.name):
                text = path.read_text()
                self.assertTrue(read(text)[0])
                self.assertEqual(movable(text), [])

    def test_a_branch_a_tag_a_short_commit_or_a_missing_version_is_refused(self):
        sha = "0123456789abcdef0123456789abcdef01234567"
        for used in ("o/r@1.100.1", "o/r@v1", f"o/r@{sha[:12]} # v1", f"o/r@{sha}", f"o/r@{sha}0 # v1", f"'o/r@v1' # {sha}"):
            for line in (f"      - uses: {used}\n", f"        uses: {used}\n"):
                self.assertEqual(movable(line), [used])
        for used in (f"o/r@{sha} # v1", f"o/r/.github/workflows/a.yml@{sha} # v1", "./.github/actions/a"):
            self.assertEqual(movable(f"      - uses: {used}\n"), [])

    def test_yaml_that_could_hide_an_action_is_refused(self):
        pinned = "      - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567 # v7\n"
        for hidden in (
            "- { uses: actions/upload-artifact@v4 }",
            "- {name: a, uses: o/r@v1}",
            "- [uses: o/r@v1]",
            "- 'uses': o/r@v1",
            '- "\\x75ses": o/r@v1',
            "- uses : o/r@v1",
            "- ? uses",
            "- !!map {uses: o/r@v1}",
            "- &a uses: o/r@v1",
            "- *a",
            "- - uses: o/r@v1",
            "-\tuses: o/r@v1",
            "- uses:",
            "- uses: >-",
            "- run: |2",
            '- name: "a',
        ):
            with self.subTest(hidden):
                self.assertEqual(len(movable(f"{pinned}      {hidden}\n")), 1)
        self.assertEqual(movable(f"{pinned}      - run: |\n          a\n\n        uses: o/r@v1\n"), ["o/r@v1"])
        self.assertEqual(movable(f"{pinned}      - |\n        a\n      - uses: o/r@v1\n"), ["o/r@v1"])
        self.assertEqual(movable(f"{pinned}      - run: |\n          echo '{{ uses: o/r@v1 }}'\n          uses: o/r@v1\n"), [])


class NightlyOnTheMac(unittest.TestCase):
    def test_only_the_mutation_gate_is_off_and_only_there(self):
        nightly = (ROOT / ".github/workflows/nightly.yml").read_text()
        step = nightly.split(STEP, 1)[1].split("\n      - ", 1)[0]
        self.assertTrue(step.startswith(MAC + "        run: |\n"))
        self.assertLess(nightly.index(STEP), nightly.index("run: ./.gatekeeper/run check --ci --nightly\n"))
        script = textwrap.dedent(step.split("run: |\n", 1)[1])
        before = (ROOT / CONFIG).read_text()
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / CONFIG
            config.parent.mkdir()
            config.write_text(before)
            env = {"PATH": "/usr/bin:/bin", "RUNNER_TEMP": tmp}
            subprocess.run(["bash", "-e", "-c", script], cwd=tmp, env=env, check=True)
            after = tomllib.loads(config.read_text())
        self.assertIn("Linux", after["off"].pop("rust/mutants"))
        self.assertEqual(after, tomllib.loads(before))

    def test_the_mutated_files_hold_no_code_for_one_system(self):
        for path in tomllib.loads((ROOT / CONFIG).read_text())["rust"]["mutants"]["paths"]:
            files = [ROOT / path] if "*" not in path else sorted((ROOT / path.removesuffix("/**")).rglob("*.rs"))
            self.assertTrue(files, path)
            for file in files:
                self.assertNotRegex(file.read_text(), ONE_SYSTEM, file.name)

    def test_code_for_one_system_or_one_processor_is_refused(self):
        for code in (
            '#[cfg(target_os = "macos")]',
            '#[cfg(target_arch = "aarch64")]',
            '#[cfg_attr(target_arch = "aarch64", inline)]',
            '#[cfg(not(target_feature = "neon"))]',
            'if cfg!(target_pointer_width = "64") {',
            '#[cfg(target_has_atomic = "128")]',
            'if std::env::consts::OS == "macos" {',
            'if std::env::consts::ARCH == "aarch64" {',
            "use std::env::consts::{ARCH, FAMILY};",
            "use std::env::{consts as host, var};",
            "use core::arch::aarch64::vaddq_u8;",
            "use std::{arch::asm, fmt};",
            'if std::arch::is_aarch64_feature_detected!("sha2") {',
            'if is_x86_feature_detected!("avx2") {',
        ):
            with self.subTest(code):
                self.assertRegex(code, ONE_SYSTEM)
        for code in ("#[cfg(test)]", '#[cfg(feature = "deep")]', "let target_branch = search::first(target);"):
            with self.subTest(code):
                self.assertNotRegex(code, ONE_SYSTEM)


if __name__ == "__main__":
    unittest.main()
