#!/usr/bin/env python3
"""Fails unless the latest full nightly run on main is green.

Usage: .github/scripts/check_nightly.py

Run by the `nightly-green` CI job, which gates `release`, and by
scripts/release.sh before anything is tagged. The nightly was red from
2026-12-10 or earlier until after v3.10.0 shipped: it opened an issue, and
nothing in the release looked at it.

Runs that say nothing about the whole are passed over: the Saturday mutation
pass, a manual run of one job, a run cancelled before any job failed. A run
older than MAX_AGE_DAYS does not count, so a nightly that stopped running
blocks a release too.

Needs `gh`, signed in (in CI: GH_TOKEN with `actions: read`, and GH_REPO).
"""

import json
import subprocess
import sys
from datetime import datetime, timedelta, timezone

WORKFLOW = "nightly.yml"
MAX_AGE_DAYS = 7
# The jobs the nightly's `report` job waits for; test_check_nightly.py fails
# when the two lists differ.
JOBS = {
    "coverage",
    "faults-long",
    "soak",
    "elle",
    "compat",
    "clients",
    "power",
    "generated-long",
    "fuzz-long",
}
PASSED = {"success", "skipped", "cancelled"}


def gh(*args):
    out = subprocess.run(["gh", *args], check=True, capture_output=True, text=True)
    return json.loads(out.stdout)


def verdict(run, jobs):
    """("green" | "red", the jobs that failed), or (None, []) for a run that
    did not go through every job."""
    # A job of a matrix is named `clients (go-client)`.
    ours = [j for j in jobs if j["name"].split(" (")[0] in JOBS]
    ran = {j["name"].split(" (")[0] for j in ours if j["conclusion"] != "skipped"}
    if ran != JOBS:
        return None, []
    failed = sorted(j["name"] for j in ours if j["conclusion"] not in PASSED)
    if failed or run["conclusion"] == "failure":
        return "red", failed
    if run["conclusion"] == "success":
        return "green", []
    return None, []


def check(runs, jobs_of, now):
    """(whether a release may go out, why). `runs` is newest first."""
    for run in runs:
        when = datetime.fromisoformat(run["createdAt"].replace("Z", "+00:00"))
        if now - when > timedelta(days=MAX_AGE_DAYS):
            break
        colour, failed = verdict(run, jobs_of(run["databaseId"]))
        if colour is None:
            continue
        at = f"{when:%Y-%m-%d %H:%M} UTC, commit {run['headSha'][:8]}, {run['url']}"
        if colour == "green":
            return True, f"the latest full nightly is green ({at})"
        return False, f"the latest full nightly is red ({at}): {', '.join(failed)}"
    return False, f"no full nightly run on main in the last {MAX_AGE_DAYS} days"


def main():
    fields = "databaseId,conclusion,createdAt,headSha,url"
    try:
        runs = gh(
            "run", "list", "--workflow", WORKFLOW, "--branch", "main",
            "--status", "completed", "--limit", "30", "--json", fields,
        )
        runs.sort(key=lambda run: run["createdAt"], reverse=True)
        ok, why = check(
            runs,
            lambda run: gh("run", "view", str(run), "--json", "jobs")["jobs"],
            datetime.now(timezone.utc),
        )
    except (OSError, subprocess.CalledProcessError) as e:
        ok, why = False, f"cannot read the nightly runs: {getattr(e, 'stderr', None) or e}"
    if ok:
        print(f"ok: {why}")
        return 0
    print(f"No release: {why}", file=sys.stderr)
    print(
        "Fix it on main, run `gh workflow run nightly.yml --ref main`, and once it is\n"
        "green re-run this check (in CI: `gh run rerun <run> --failed`).",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
