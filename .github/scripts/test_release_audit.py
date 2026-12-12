import datetime
import json
import subprocess
import unittest
from unittest.mock import patch

from check_waivers import check, read
from release_audit import main

CLEAN = {
    "database": {"advisory-count": 1}, "lockfile": {"dependency-count": 1},
    "settings": {"ignore": []}, "warnings": {},
    "vulnerabilities": {"found": False, "count": 0, "list": []},
}
REVIEW = read(".cargo/advisory-review.toml")


def response(data):
    return subprocess.CompletedProcess([], 0, stdout=json.dumps(data))


def warning(group):
    item = {"advisory": {"id": REVIEW["scope"][group][0]}}
    return dict(CLEAN, warnings={"unmaintained": [item]})


class ReleaseChecks(unittest.TestCase):
    def test_both_reports_required(self):
        with patch("release_audit.subprocess.run", side_effect=[
            response(warning("shared")), response(CLEAN)
        ]) as run:
            main()
            self.assertEqual(len(run.call_args_list), 2)
            self.assertTrue(run.call_args_list[1].args[0][-1].endswith("/tray/Cargo.lock"))

    def test_fail_closed(self):
        for report in [{}, dict(CLEAN, vulnerabilities={"found": True}),
                       dict(CLEAN, warnings=None), warning("benchmark_only"),
                       dict(CLEAN, settings={"ignore": ["hidden"]})]:
            with self.subTest(report=report), patch("release_audit.subprocess.run",
                    return_value=response(report)), self.assertRaises((KeyError, ValueError)):
                main()
        for failure in [response(warning("shared")), subprocess.CompletedProcess([], 0, stdout=b""),
                        subprocess.CalledProcessError(1, ["cargo", "audit"])]:
            with patch("release_audit.subprocess.run", side_effect=[response(CLEAN), failure]), \
                    self.assertRaises((ValueError, subprocess.CalledProcessError)):
                main()

    def test_waiver_drift_and_expiry(self):
        audit = read(".cargo/audit.toml")["advisories"]["ignore"]
        deny = read("deny.toml")["advisories"]["ignore"]
        due = REVIEW["review_by"]
        check(REVIEW, audit, deny, due)
        for args in [(audit[:-1], deny, due), (audit, deny + ["extra"], due),
                     (audit, deny, due + datetime.timedelta(days=1))]:
            with self.assertRaises(ValueError):
                check(REVIEW, *args)
