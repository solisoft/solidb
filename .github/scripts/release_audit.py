"""Audit the exact release lockfiles, independent of global Cargo waivers."""
import json
import subprocess
import tempfile

from check_waivers import ROOT, read


def validate(report, allowed):
    if (report["database"]["advisory-count"] <= 0
            or report["lockfile"]["dependency-count"] <= 0
            or report["settings"]["ignore"] != []):
        raise ValueError("Incomplete or pre-filtered audit")
    if report["vulnerabilities"] != {"found": False, "count": 0, "list": []}:
        raise ValueError("Release dependency vulnerability")
    if not isinstance(report["warnings"], dict):
        raise ValueError("Missing warning inventory")
    for category, warnings in report["warnings"].items():
        if category not in ("unmaintained", "unsound") or not isinstance(warnings, list):
            raise ValueError(f"Unreviewed warning category: {category}")
        for warning in warnings:
            advisory = warning["advisory"]["id"]
            if advisory not in allowed:
                raise ValueError(f"Unreviewed warning: {advisory}")
            print(f"Reviewed {category} warning: {advisory}")


def main():
    scope = read(".cargo/advisory-review.toml")["scope"]
    server = set(scope["shared"] + scope["lockfile_only"])
    # Running outside the checkout prevents .cargo/audit.toml from hiding
    # findings before we apply the narrower release policy.
    with tempfile.TemporaryDirectory() as work:
        for path, allowed in [("Cargo.lock", server), ("tray/Cargo.lock", set())]:
            print(f"Auditing {path}", flush=True)
            result = subprocess.run(
                ["cargo", "audit", "--json", "--file", str(ROOT / path)],
                cwd=work, stdout=subprocess.PIPE, check=True,
            )
            validate(json.loads(result.stdout), allowed)


if __name__ == "__main__":
    main()
