"""Select a GitHub event's Git range and summarize Gatekeeper's machine report."""

import json
import os
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

REPORT = Path("target/gatekeeper/report.json")
SHA = re.compile("[0-9a-f]{40}")
GATE = re.compile("[a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+")
LABELS = {
    "passed": "Passed",
    "cached": "Cached",
    "skipped": "Skipped",
    "off": "Disabled",
    "failed": "Failed",
    "over-budget": "Over budget",
    "no-input": "No PR body",
}


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def commit(value):
    if not isinstance(value, str) or not SHA.fullmatch(value) or value == "0" * 40:
        raise ValueError("Expected a full commit ID")
    return value


def ancestor(before, head):
    if (
        not isinstance(before, str)
        or not SHA.fullmatch(before)
        or before in ("0" * 40, head)
    ):
        return False
    return (
        subprocess.run(
            ["git", "merge-base", "--is-ancestor", before, head],
            stderr=subprocess.DEVNULL,
            check=False,
        ).returncode
        == 0
    )


def selection(kind, event, head, body_path):
    args = ["check", "--ci"]
    if kind == "pull_request":
        pr = event["pull_request"]
        number = event["number"]
        base, source = commit(pr["base"]["sha"]), commit(pr["head"]["sha"])
        if type(number) is not int or number < 1:
            raise ValueError("Invalid pull request number")
        if head != source and (
            git("rev-parse", "HEAD^1"),
            git("rev-parse", "HEAD^2"),
        ) != (base, source):
            raise ValueError("Checkout does not match the pull request")
        body_path.write_text(pr["body"] or "", encoding="utf-8")
        args += ["--pr", str(number), "--base", base, "--pr-body", str(body_path)]
        return args, source, f"PR #{number} · base {base[:12]} · head {source[:12]}"

    if kind != "push" or event.get("ref") not in (
        "refs/heads/staging",
        "refs/heads/main",
    ):
        raise ValueError("Unsupported CI event")
    if commit(event["after"]) != head:
        raise ValueError("Push does not match the checkout")
    branch = event["ref"].split("/")[-1]
    args += ["--push", branch]
    before = event.get("before")
    if ancestor(before, head):
        args += ["--base", before]
        if branch == "staging" and git(
            "diff", "--no-renames", "--name-only", before, head
        ):
            return args, head, f"Staging push · {before[:12]} → {head[:12]}"
    args.append("--all")
    return args, head, f"Full {branch} push · {head[:12]}"


def rows(report, push):
    rows_by_gate = {}
    for job in report["jobs"]:
        if job["host"]["kind"] != "ci":
            raise ValueError("Expected a CI-mode report")
        if not job["gates"]:
            raise ValueError("Empty Gatekeeper job")
        for gate in job["gates"]:
            name, value = gate["id"], gate["outcome"]
            if not GATE.fullmatch(name) or name in rows_by_gate:
                raise ValueError("Invalid or duplicate gate")
            if value == "over-budget":
                result, detail = value, None
            elif isinstance(value, dict) and len(value) == 1:
                result, detail = next(iter(value.items()))
                if (
                    result not in ("passed", "cached", "failed", "skipped", "off")
                    or detail is None
                ):
                    raise ValueError("Unknown Gatekeeper outcome")
            else:
                raise ValueError("Invalid Gatekeeper outcome")
            if result == "passed" and (
                not isinstance(detail, dict) or type(detail.get("slow")) is not bool
            ):
                raise ValueError("Missing pass evidence")
            if result == "cached" and (
                not isinstance(detail, dict)
                or not isinstance(detail.get("proof"), dict)
                or type(detail["proof"].get("at")) is not int
                or type(detail.get("took")) is not int
            ):
                raise ValueError("Missing cache evidence")
            if (
                push
                and name == "core/pr-body"
                and result == "passed"
                and gate.get("note") == "no PR body: nothing to check"
            ):
                result = "no-input"
            label = LABELS[result]
            if result == "skipped" and detail in ("out-of-scope", "nightly"):
                label += " · " + detail
            rows_by_gate[name] = (result, label)
    if not rows_by_gate:
        raise ValueError("Empty Gatekeeper report")
    return rows_by_gate


def summarize(report, args, stream):
    gates = rows(report, "--push" in args)
    counts = Counter(result for result, _ in gates.values())
    print(
        " · ".join(f"{text} {counts[k]}" for k, text in LABELS.items() if counts[k]),
        file=stream,
    )
    print("\n| Gate | Result |\n| --- | --- |", file=stream)
    for name, (_, label) in gates.items():
        print(f"| \x60{name}\x60 | {label} |", file=stream)
    if "--all" in args and gates.get("rust/test", (None,))[0] not in (
        "passed",
        "cached",
    ):
        raise ValueError("Full push requires successful Rust tests")
    if not (counts["passed"] or counts["cached"]):
        raise ValueError("No checks executed")
    return not (counts["failed"] or counts["over-budget"])


def main():
    head = commit(git("rev-parse", "HEAD"))
    if head != os.environ["GITHUB_SHA"] or REPORT.is_symlink() or REPORT.exists():
        raise ValueError("Expected the event checkout with no previous report")
    event = json.loads(
        Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8")
    )
    args, proof, scope = selection(
        os.environ["GITHUB_EVENT_NAME"],
        event,
        head,
        Path(os.environ["RUNNER_TEMP"]) / "pr-body.md",
    )
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a", encoding="utf-8") as stream:
        print(
            f"### {scope}\n\nChecked commit \x60{head}\x60\n", file=stream, flush=True
        )
        run = subprocess.run(
            ["./.gatekeeper/run", *args],
            env=dict(os.environ, GATEKEEPER_HEAD=proof),
            check=False,
        )
        try:
            if REPORT.is_symlink():
                raise ValueError("Unexpected report link")
            ok = summarize(json.loads(REPORT.read_text(encoding="utf-8")), args, stream)
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(
                "\n**Incomplete check evidence.** Inspect the gates log.", file=stream
            )
            raise RuntimeError("Gatekeeper did not supply valid CI evidence") from error
        if run.returncode:
            print("\n**Gatekeeper exited with an error.**", file=stream)
        return run.returncode or int(not ok)


if __name__ == "__main__":
    sys.exit(main())
