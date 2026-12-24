#!/usr/bin/env python3
"""Tests of check_nightly.py. Run: python3 .github/scripts/test_check_nightly.py"""

import re
import unittest
from datetime import datetime, timezone
from pathlib import Path

from check_nightly import JOBS, check

NOW = datetime(2026, 12, 22, 12, tzinfo=timezone.utc)


def jobs(only=None, **conclusions):
    """Every job a success but those given; with `only`, the rest skipped."""
    out = []
    for name in JOBS:
        default = "success" if only in (None, name) else "skipped"
        out.append({"name": name, "conclusion": conclusions.get(name, default)})
    return out + [{"name": "mutants", "conclusion": "skipped"}]


def released(*runs):
    """`runs`, newest first: (day of December, conclusion, jobs)."""
    listed = [
        {"databaseId": i, "conclusion": c, "createdAt": f"2026-12-{day:02}T03:00:00Z",
         "headSha": "0123456789", "url": "u"}
        for i, (day, c, _) in enumerate(runs)
    ]
    return check(listed, lambda i: runs[i][2], NOW)


class CheckNightly(unittest.TestCase):
    def test_the_latest_full_run_decides(self):
        red = jobs(coverage="failure")
        self.assertTrue(released((22, "success", jobs()), (21, "failure", red))[0])
        ok, why = released((22, "failure", red), (21, "success", jobs()))
        self.assertFalse(ok)
        self.assertIn("coverage", why)
        self.assertFalse(released((22, "failure", jobs(soak="timed_out")))[0])

    def test_one_leg_of_a_matrix_is_enough_to_be_red(self):
        legs = [j for j in jobs() if j["name"] != "clients"] + [
            {"name": "clients (go-client)", "conclusion": "success"},
            {"name": "clients (js-client)", "conclusion": "failure"},
        ]
        ok, why = released((22, "failure", legs))
        self.assertFalse(ok)
        self.assertIn("clients (js-client)", why)

    def test_partial_runs_are_passed_over(self):
        alone = (22, "success", jobs(only="elle"))
        saturday = (22, "success", jobs(only="none of them"))
        cancelled = (22, "cancelled", jobs(soak="cancelled"))
        for run in (alone, saturday, cancelled):
            self.assertFalse(released(run)[0])
            self.assertTrue(released(run, (21, "success", jobs()))[0])
            self.assertFalse(released(run, (21, "failure", jobs(elle="failure")))[0])

    def test_a_run_cancelled_after_a_failure_is_red(self):
        run = (22, "cancelled", jobs(soak="cancelled", elle="failure"))
        self.assertFalse(released(run, (21, "success", jobs()))[0])

    def test_no_recent_run_blocks(self):
        self.assertFalse(released()[0])
        self.assertFalse(released((10, "success", jobs()))[0])

    def test_the_jobs_are_those_the_nightly_reports_on(self):
        root = Path(__file__).resolve().parents[2]
        text = (root / ".github/workflows/nightly.yml").read_text()
        needs = re.search(r"\n  report:\n    needs: \[([^\]]*)\]", text).group(1)
        self.assertEqual(JOBS, {name.strip() for name in needs.split(",")})


if __name__ == "__main__":
    unittest.main()
