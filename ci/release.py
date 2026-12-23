"""Check a v0.x.y milestone tag and write its release notes from CHANGELOG.md (#281)."""

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

TAG = re.compile(r"v(0\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))")
RELATIVE_LINK = re.compile(r"\]\((?![a-z]+:|#)([^)\s]+)\)")


class Refused(Exception):
    pass


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True, check=False)


def section(changelog, version):
    found = re.search(
        rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## |\Z)",
        changelog,
        re.MULTILINE | re.DOTALL,
    )
    body = found.group(1).strip() if found else ""
    if not body:
        raise Refused(f"CHANGELOG.md has no notes under `## [{version}]`")
    return body


def notes(tag, sha, repo):
    named = TAG.fullmatch(tag)
    if not named:
        raise Refused(f"`{tag}` is not a v0.x.y tag")
    version = named.group(1)
    tagged = git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").stdout.strip()
    if tagged != sha:
        raise Refused(f"{tag} names {tagged or 'no commit'}, not {sha}")
    if git("merge-base", "--is-ancestor", sha, "refs/remotes/origin/main").returncode:
        raise Refused(f"{tag} is on {sha}, which is not on main")
    cargo = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    crate = cargo["workspace"]["package"]["version"]
    if crate != version:
        raise Refused(f"{tag} does not match the crate version {crate}")
    body = section(Path("CHANGELOG.md").read_text(encoding="utf-8"), version)
    return RELATIVE_LINK.sub(rf"](https://github.com/{repo}/blob/{tag}/\1)", body)


def main():
    try:
        body = notes(os.environ["TAG"], os.environ["SHA"], os.environ["REPO"])
    except Refused as why:
        print(f"::error::release refused: {why}")
        return 1
    Path(sys.argv[1]).write_text(body + "\n", encoding="utf-8")
    print(body)
    return 0


if __name__ == "__main__":
    sys.exit(main())
