import os
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from ci import release

WORKFLOW = Path(__file__).parents[2] / ".github/workflows/release.yml"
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


if __name__ == "__main__":
    unittest.main()
