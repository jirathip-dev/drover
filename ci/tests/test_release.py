import hashlib
import os
import re
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from ci import release

WORKFLOW = Path(__file__).parents[2] / ".github/workflows/release.yml"
SIGN = Path(__file__).parents[1] / "release-sign.sh"
CHANGELOG = """# Changelog

## [Unreleased]

- Not out yet.

## [0.2.0] - 2026-01-02

### Added

- A [guide](docs/guide.md#start), a [site](https://example.com) and an [anchor](#top).

## [0.1.0]

- First.
"""
SHA = "0123456789abcdef0123456789abcdef01234567"
GH = """#!/bin/sh
echo "$*" >> "$LOG"
case "$1 $2" in
  "api --paginate") [ -z "$API_FAILS" ] || exit 1; printf '%s' "$MILESTONES" ;;
  "release view") exit 1 ;;
esac
"""
APPLE = """#!/bin/sh
tool=${0##*/}
echo "$tool $*" >> "$LOG"
case "$tool $*" in
  "$FAILS"*) exit 1 ;;
  "xcrun notarytool submit"*) printf '{"id": "42", "status": "%s"}' "$STATUS" ;;
  "codesign -dvv"*) printf '%s\\n' "$SIGNATURE" >&2 ;;
esac
"""
SECRETS = ("MACOS_CERT_P12", "MACOS_CERT_PASSWORD", "ASC_API_KEY_P8", "ASC_API_KEY_ID", "ASC_API_ISSUER_ID")
SIGNATURE = (
    "Identifier=drover",
    "CodeDirectory v=20500 size=22960 flags=0x10000(runtime) hashes=712+2 location=embedded",
    "Authority=Developer ID Application: Alice (ABCDE12345)",
    "Timestamp=1 Jan 2026 at 00:00:00",
)
MAC = "drover-aarch64-apple-darwin"
LINUX = "drover-x86_64-unknown-linux-gnu"
SIGNED = "signed-aarch64-apple-darwin"
CHOSEN = "${{ needs.sign.outputs.macos }}"


def read_jobs():
    parts = re.split(r"\n  (\w+):\n", WORKFLOW.read_text().split("\njobs:", 1)[1])[1:]
    return dict(zip(parts[::2], parts[1::2]))


def artifacts(job, action):
    steps = [step for step in job.split("\n      - ") if f"uses: actions/{action}-artifact@" in step]
    return [name for step in steps for name in re.findall(r"^ +name: (.*)", step, re.MULTILINE) or ["every artifact"]]


class Milestone(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        original = Path.cwd()
        os.chdir(tmp.name)
        self.addCleanup(os.chdir, original)
        self.git("init", "-q")
        self.main = self.commit("0.2.0", CHANGELOG)
        self.git("update-ref", "refs/remotes/origin/main", self.main)

    def git(self, *args):
        config = ("user.email=test@example.com", "user.name=Test", "commit.gpgsign=false", "tag.gpgsign=false")
        flags = [part for value in config for part in ("-c", value)]
        return subprocess.check_output(["git", *flags, *args], text=True).strip()

    def commit(self, version, changelog):
        Path("Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        Path("CHANGELOG.md").write_text(changelog)
        self.git("add", ".")
        self.git("commit", "-qm", "change", "--allow-empty")
        return self.git("rev-parse", "HEAD")

    def notes(self, tag, sha):
        self.git("tag", "-f", tag, sha)
        return release.notes(tag, sha, "o/r")

    def refused(self, tag, sha, why):
        with self.assertRaisesRegex(release.Refused, why):
            self.notes(tag, sha)

    def test_notes_are_the_versions_section_with_links_that_work_on_github(self):
        self.assertEqual(
            self.notes("v0.2.0", self.main),
            "### Added\n\n- A [guide](https://github.com/o/r/blob/v0.2.0/docs/guide.md#start), "
            "a [site](https://example.com) and an [anchor](#top).",
        )

    def test_an_annotated_tag_on_an_older_main_commit_is_accepted(self):
        tip = self.commit("0.3.0", CHANGELOG)
        self.git("update-ref", "refs/remotes/origin/main", tip)
        self.git("checkout", "-q", self.main)
        self.git("tag", "-am", "milestone", "v0.2.0", self.main)
        self.assertIn("### Added", release.notes("v0.2.0", self.main, "o/r"))

    def test_a_commit_off_main_is_refused(self):
        self.refused("v0.2.0", self.commit("0.2.0", CHANGELOG), "not on main")

    def test_a_tag_that_moved_is_refused(self):
        self.git("tag", "v0.2.0", self.commit("0.2.0", CHANGELOG))
        with self.assertRaisesRegex(release.Refused, "names"):
            release.notes("v0.2.0", self.main, "o/r")

    def test_another_crate_version_is_refused(self):
        self.refused("v0.1.0", self.main, "crate version 0.2.0")

    def test_a_missing_or_empty_section_is_refused(self):
        for changelog in ("## [0.1.0]\n\n- First.\n", "## [0.2.0]\n\n## [0.1.0]\n\n- First.\n"):
            sha = self.commit("0.2.0", changelog)
            self.git("update-ref", "refs/remotes/origin/main", sha)
            self.refused("v0.2.0", sha, "no notes")

    def test_only_v0_x_y_tags_are_milestones(self):
        for tag in ("v1.0.0", "v0.2", "v0.2.0-rc.1", "v0.02.0", "vnext"):
            self.refused(tag, self.main, "not a v0.x.y tag")


class Publish(unittest.TestCase):
    def publish(self, tag="", branch="", milestones=(), api_fails=""):
        step = WORKFLOW.read_text().split("- name: publish\n", 1)[1].split("run: |\n", 1)[1]
        script = textwrap.dedent(step.split("\n      - name:", 1)[0])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gh = root / "gh"
            gh.write_text(GH)
            gh.chmod(0o755)
            if tag:
                (root / "notes.md").write_text("notes")
            env = {
                "PATH": f"{root}:{os.environ['PATH']}",
                "LOG": str(root / "log"),
                "MILESTONES": "\n".join(milestones),
                "API_FAILS": api_fails,
                "SHA": SHA,
                "REPO": "o/r",
                "TAG": tag,
                "BRANCH": branch,
            }
            done = subprocess.run(["bash", "-e", "-c", script], cwd=root, env=env, check=False)
            return done.returncode, (root / "log").read_text().splitlines()

    def published(self, **kinds):
        code, calls = self.publish(**kinds)
        self.assertEqual(code, 0)
        words = calls[-1].split()
        self.assertEqual(words[:2] + words[3:6], ["release", "edit", "-R", "o/r", "--draft=false"])
        return words[2], words[6]

    def test_a_main_build_is_latest_only_while_there_is_no_milestone(self):
        self.assertEqual(self.published(branch="main"), ("build-0123456", "--latest"))
        self.assertEqual(self.published(branch="main", milestones=["v0.2.0"]), ("build-0123456", "--latest=false"))

    def test_a_staging_build_stays_a_prerelease(self):
        for milestones in ([], ["v0.2.0"]):
            published = self.published(branch="staging", milestones=milestones)
            self.assertEqual(published, ("build-staging-0123456", "--prerelease"))

    def test_the_newest_milestone_is_latest_by_version(self):
        self.assertEqual(self.published(tag="v0.2.0"), ("v0.2.0", "--latest"))
        self.assertEqual(self.published(tag="v0.10.0", milestones=["v0.9.1", "v0.2.0"]), ("v0.10.0", "--latest"))
        self.assertEqual(self.published(tag="v0.9.2", milestones=["v0.10.0", "v0.9.1"]), ("v0.9.2", "--latest=false"))

    def test_unreadable_releases_publish_nothing(self):
        code, calls = self.publish(branch="main", api_fails="1")
        self.assertNotEqual(code, 0)
        self.assertEqual(len(calls), 1)


class Sign(unittest.TestCase):
    def sign(self, signature=SIGNATURE, status="Accepted", fails="nothing", missing=""):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for tool in ("security", "codesign", "xcrun", "ditto"):
                (root / tool).write_text(APPLE)
                (root / tool).chmod(0o755)
            (root / "scratch").mkdir()
            env = {name: "c2VjcmV0" for name in SECRETS if name != missing} | {
                "PATH": f"{root}:{os.environ['PATH']}",
                "TMPDIR": str(root / "scratch"),
                "LOG": str(root / "log"),
                "SIGNATURE": "\n".join(signature),
                "STATUS": status,
                "FAILS": fails,
            }
            done = subprocess.run(["sh", SIGN, "drover"], env=env, capture_output=True, text=True, check=False)
            self.assertEqual(list((root / "scratch").iterdir()), [], "secrets left on disk")
            self.assertNotIn("c2VjcmV0", done.stdout + done.stderr)
            log = root / "log"
            return done.returncode, log.read_text().splitlines() if log.exists() else []

    def test_the_file_is_signed_then_notarized_then_verified(self):
        code, calls = self.sign()
        self.assertEqual(code, 0)
        steps = [c for c in calls if c.startswith(("codesign", "xcrun"))]
        self.assertRegex(steps[0], "--options runtime --timestamp --identifier drover .*Developer ID Application drover$")
        self.assertNotIn("entitlements", steps[0])
        self.assertIn("notarytool submit", steps[1])
        self.assertEqual(steps[2:], ["codesign -dvv drover", "codesign -v -R=notarized --check-notarization drover"])
        self.assertIn("security delete-keychain", calls[-1])

    def test_any_failed_step_fails_the_run_and_removes_the_keychain(self):
        steps = ("security import", "codesign --force", "xcrun notarytool submit", "codesign -v -R=notarized")
        broken = [{"fails": step} for step in steps] + [{"status": "Invalid"}]
        broken += [{"signature": SIGNATURE[:i] + SIGNATURE[i + 1 :]} for i in range(len(SIGNATURE))]
        for how in broken:
            with self.subTest(how):
                code, calls = self.sign(**how)
                self.assertNotEqual(code, 0)
                self.assertIn("security delete-keychain", calls[-1])

    def test_a_missing_secret_stops_before_anything_runs(self):
        for name in SECRETS:
            code, calls = self.sign(missing=name)
            self.assertNotEqual(code, 0)
            self.assertEqual(calls, [])

    def test_the_secrets_are_in_one_step_of_a_job_that_compiles_and_starts_nothing(self):
        self.assertNotIn("pull_request", WORKFLOW.read_text())
        jobs = read_jobs()
        order = {job: re.findall(r"^    needs: (.*)", text, re.MULTILINE) for job, text in jobs.items()}
        after = {"check": [], "build": ["check"], "sign": ["build"], "verify": ["sign"], "publish": ["[sign, verify]"]}
        self.assertEqual(order, after)
        top, script, built, sign, digest, signed = jobs["sign"].split("\n      - ")
        self.assertNotIn("env:", top)
        for step in (script, built, sign, digest, signed):
            self.assertIn("if: env.TAG != '' || env.BRANCH == 'main'\n", step)
        self.assertIn("ref: ${{ github.workflow_sha }}\n          path: signing\n", script)
        self.assertEqual(re.findall(r"(\w+): \$\{\{ secrets\.(\w+) \}\}", sign), [(name, name) for name in SECRETS])
        elsewhere = re.sub(r"^#.*", "", WORKFLOW.read_text().replace(sign, ""), flags=re.MULTILINE)
        for word in ("secrets", *SECRETS):
            self.assertNotIn(word.lower(), elsewhere.lower())
        self.assertEqual(re.findall(r"run: (.*)", sign), [f"sh signing/ci/release-sign.sh dist/{MAC}"])
        said = f'echo "sha256=$(shasum -a 256 dist/{MAC} | cut -d \' \' -f 1)" >> "$GITHUB_OUTPUT"'
        self.assertEqual(re.findall(r"run: (.*)", jobs["sign"].replace(sign, "")), [said])
        self.assertIn("      sha256: ${{ steps.signed.outputs.sha256 }}\n", top)

    def test_the_built_file_is_kept_and_the_signed_one_is_verified_and_published(self):
        jobs = read_jobs()
        self.assertEqual(
            {job: artifacts(text, "upload") for job, text in jobs.items()},
            {
                "check": ["notes"],
                "build": ["drover-${{ matrix.target }}"],
                "sign": [SIGNED],
                "verify": [],
                "publish": [],
            },
        )
        self.assertEqual(
            {job: artifacts(text, "download") for job, text in jobs.items()},
            {
                "check": [],
                "build": [],
                "sign": [MAC],
                "verify": ["${{ matrix.artifact }}"],
                "publish": [CHOSEN, LINUX, "notes"],
            },
        )
        self.assertIn(f"path: dist/{MAC}\n", jobs["sign"].split(f"name: {SIGNED}\n", 1)[1])
        choice = f"macos: ${{{{ (env.TAG != '' || env.BRANCH == 'main') && '{SIGNED}' || '{MAC}' }}}}\n"
        self.assertIn(f"    outputs:\n      {choice}", jobs["sign"])


class Checksums(unittest.TestCase):
    def checksums(self, digest, swapped=False, **where):
        step = read_jobs()["publish"].split("- name: checksums\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("SIGNED: ${{ needs.sign.outputs.sha256 }}\n", step)
        script = textwrap.dedent(step.split("run: |\n", 1)[1])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for folder, file in (("macos", MAC), ("linux", LINUX), ("linux", MAC), ("notes", "notes.md")):
                (root / folder).mkdir(exist_ok=True)
                (root / folder / file).write_text(folder)
            if swapped:
                (root / "macos" / MAC).write_text("other")
            env = {"PATH": os.environ["PATH"], "TAG": "", "BRANCH": "", "SIGNED": digest} | where
            done = subprocess.run(["bash", "-e", "-c", script], cwd=root, env=env, capture_output=True, check=False)
            sums = root / "dist" / "SHA256SUMS"
            return done.returncode, sums.read_text() if sums.exists() else ""

    def test_only_the_file_that_was_signed_is_published(self):
        signed, linux = (hashlib.sha256(text).hexdigest() for text in (b"macos", b"linux"))
        sums = f"{signed}  {MAC}\n{linux}  {LINUX}\n"
        for where in ({"TAG": "v0.2"}, {"BRANCH": "main"}):
            self.assertEqual(self.checksums(signed, **where), (0, sums))
            self.assertNotEqual(self.checksums(signed, swapped=True, **where)[0], 0)
            self.assertNotEqual(self.checksums("", **where)[0], 0)
        self.assertEqual(self.checksums("", BRANCH="staging"), (0, sums))


class Verify(unittest.TestCase):
    def verify(self, target, said):
        step = read_jobs()["verify"].split("- name: version names the commit\n", 1)[1]
        script = textwrap.dedent(step.split("run: |\n", 1)[1])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.2.0"\n')
            (root / "dist").mkdir()
            binary = root / "dist" / f"drover-{target}"
            binary.write_text(f'#!/bin/sh\necho "$*" > "{root}/log"\necho "{said}"\n')
            binary.chmod(0o644)
            env = {"PATH": os.environ["PATH"], "TARGET": target, "SHA": SHA}
            done = subprocess.run(["bash", "-e", "-c", script], cwd=root, env=env, capture_output=True, check=False)
            self.assertEqual((root / "log").read_text(), "--version\n")
            return done.returncode

    def test_both_published_files_are_started_on_their_own_system(self):
        verify = read_jobs()["verify"]
        self.assertEqual(
            re.findall(r"- os: (\S+)\n +target: (\S+)\n +artifact: (.*)", verify),
            [("macos-latest", "aarch64-apple-darwin", CHOSEN), ("ubuntu-22.04", "x86_64-unknown-linux-gnu", LINUX)],
        )
        self.assertIn("    runs-on: ${{ matrix.os }}\n", verify)
        self.assertIn("      TARGET: ${{ matrix.target }}\n", verify)
        self.assertNotRegex(verify, r"\bif:|continue-on-error")

    def test_a_file_without_run_permission_must_start_and_name_the_version_and_commit(self):
        for target in ("aarch64-apple-darwin", "x86_64-unknown-linux-gnu"):
            with self.subTest(target):
                self.assertEqual(self.verify(target, f"drover 0.2.0 ({SHA})"), 0)
                for said in (f"drover 0.1.0 ({SHA})", f"drover 0.2.0 ({SHA[::-1]})", "drover 0.2.0", ""):
                    self.assertNotEqual(self.verify(target, said), 0, said)


if __name__ == "__main__":
    unittest.main()
