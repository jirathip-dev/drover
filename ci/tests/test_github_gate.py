import io
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ci import github_gate as ci


def sample(name, outcome):
    return {"id": name, "outcome": outcome}


def report(*gates, host="ci"):
    return {"jobs": [{"host": {"kind": host}, "gates": gates}]}


class Routing(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        original = Path.cwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, original)
        ci.git("init", "-q")
        self.commits = []
        for name in ("base", "rust", "docs"):
            Path(name).write_text(name)
            ci.git("add", name)
            ci.git(
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                name,
            )
            self.commits.append(ci.git("rev-parse", "HEAD"))
        self.base, self.middle, self.head = self.commits
        self.event = {
            "ref": "refs/heads/staging",
            "before": self.base,
            "after": self.head,
        }
        self.body = self.root / "body"

    def push(self, **overrides):
        return ci.selection("push", self.event | overrides, self.head, self.body)[0]

    def test_staging_uses_previous_push_not_last_parent_or_staging_tip(self):
        ci.git("update-ref", "refs/remotes/origin/staging", self.head)
        self.assertEqual(
            self.push(), ["check", "--ci", "--push", "staging", "--base", self.base]
        )
        self.assertEqual(
            ci.git("diff", "--name-only", self.base, self.head).splitlines(),
            ["docs", "rust"],
        )

    def test_main_and_missing_or_invalid_ranges_run_all(self):
        self.assertIn("--all", self.push(ref="refs/heads/main"))
        for first in (None, "", "0" * 40, "b" * 40, self.head, "--help"):
            args = self.push(before=first)
            self.assertIn("--all", args)
            self.assertNotIn("--base", args)
        with self.assertRaises(ValueError):
            self.push(after=self.middle)
        with self.assertRaises(ValueError):
            self.push(ref="refs/heads/other")

    def test_no_change_or_non_ancestor_does_not_report_an_empty_delta(self):
        ci.git(
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "empty",
        )
        other = ci.git("rev-parse", "HEAD")
        args, _, _ = ci.selection(
            "push", dict(self.event, before=self.head, after=other), other, self.body
        )
        self.assertIn("--all", args)
        self.assertIn("--all", self.push(before=other))

    def test_pr_body_is_data_and_uses_event_head(self):
        pr = {
            "head": {"sha": self.head},
            "base": {"sha": self.base},
            "body": "note\n$(false)\n",
        }
        event = {"number": 7, "pull_request": pr}
        args, proof, _ = ci.selection("pull_request", event, self.head, self.body)
        self.assertEqual(
            args,
            [
                "check",
                "--ci",
                "--pr",
                "7",
                "--base",
                self.base,
                "--pr-body",
                str(self.body),
            ],
        )
        self.assertEqual(self.body.read_text(), pr["body"])
        self.assertEqual(proof, self.head)

    def test_pr_merge_must_match_both_event_commits(self):
        commit = ci.git(
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            self.middle,
            "-p",
            self.head,
            "-m",
            "merge",
        )
        ci.git("checkout", "--detach", "-q", commit)
        pr = {"base": {"sha": self.middle}, "head": {"sha": self.head}, "body": None}
        event = {"number": 8, "pull_request": pr}
        args, proof, _ = ci.selection("pull_request", event, commit, self.body)
        self.assertEqual(proof, self.head)
        self.assertIn(self.middle, args)
        self.assertEqual(self.body.read_text(), "")
        for key in ("head", "base"):
            wrong = dict(pr, **{key: {"sha": self.base}})
            with self.assertRaises(ValueError):
                ci.selection(
                    "pull_request", dict(event, pull_request=wrong), commit, self.body
                )

    def test_ci_preserves_exit_status_and_rejects_stale_report(self):
        path = self.root / "event"
        path.write_text(json.dumps(self.event))
        summary = self.root / "summary"
        ci.REPORT.parent.mkdir(parents=True)

        def runner(args, **kwargs):
            self.assertEqual(kwargs["env"]["GATEKEEPER_HEAD"], self.head)
            self.assertEqual(args, ["./.gatekeeper/run", *self.push_args])
            ci.REPORT.write_text(
                json.dumps(report(sample("rust/test", {"passed": {"slow": False}})))
            )
            return subprocess.CompletedProcess(args, 17)

        self.push_args = self.push()
        with (
            patch.dict(
                os.environ,
                GITHUB_EVENT_NAME="push",
                GITHUB_SHA=self.head,
                RUNNER_TEMP=str(self.root),
                GITHUB_EVENT_PATH=str(path),
                GITHUB_STEP_SUMMARY=str(summary),
            ),
            patch.object(ci, "ancestor", return_value=True),
            patch.object(
                ci,
                "git",
                side_effect=lambda *a: self.head if a[0] == "rev-parse" else "rust",
            ),
            patch.object(ci.subprocess, "run", side_effect=runner),
        ):
            with patch.object(
                ci.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)
            ):
                with self.assertRaises(RuntimeError):
                    ci.main()
                self.assertIn("Incomplete check evidence", summary.read_text())
            self.assertEqual(ci.main(), 17)
            self.assertIn("rust/test", summary.read_text())
            with self.assertRaises(ValueError):
                ci.main()


class Summary(unittest.TestCase):
    def test_show_each_outcome_without_private_payloads(self):
        pr = sample("core/pr-body", {"passed": {"slow": False}})
        pr["note"] = "no PR body: nothing to check"
        data = report(
            pr,
            sample("core/rules", {"passed": {"slow": True}}),
            sample(
                "core/pin",
                {
                    "cached": {
                        "proof": {"at": 7, "commit": "not for the summary"},
                        "took": 23,
                    }
                },
            ),
            sample("rust/fmt", {"skipped": "out-of-scope"}),
            sample("rust/mutants", {"skipped": "nightly"}),
            sample("rust/doctest", {"off": "not for the summary"}),
            sample("rust/test", {"failed": "not for the summary"}),
            sample("local/test", "over-budget"),
        )
        out = io.StringIO()
        self.assertFalse(ci.summarize(data, ["--push", "staging"], out))
        text = out.getvalue()
        for word in (
            "Passed 1",
            "Cached 1",
            "Skipped 2",
            "Disabled 1",
            "Failed 1",
            "Over budget 1",
            "No PR body 1",
        ):
            self.assertIn(word, text)
        self.assertNotIn("not for the summary", text)
        self.assertEqual(text.count("| \x60"), 8)

    def test_fail_closed_on_incomplete_evidence(self):
        good = sample("core/arch", {"passed": {"slow": False}})
        for data in (
            report(),
            report(good, host="lane"),
            report(good, good),
            report(sample("rust/test", {"other": 1})),
            report(sample("rust/test", {"passed": {}})),
            report(sample("rust/test", {"passed": {"slow": "false"}})),
            report(sample("rust/test", {"cached": {}})),
            report(sample("rust/test", {"skipped": "nightly"})),
            report(sample("bad|id", {"passed": {}})),
        ):
            with self.assertRaises(ValueError):
                ci.summarize(data, [], io.StringIO())
        with self.assertRaises(ValueError):
            ci.summarize(report(good), ["--all"], io.StringIO())
