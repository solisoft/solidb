#!/usr/bin/env python3
"""Line coverage of SoliDB, part by part, from `cargo llvm-cov` (card #1172).

    cargo llvm-cov report --profile ci --json --summary-only --output-path cov.json
    scripts/coverage_summary.py cov.json                 # Markdown report on stdout
    scripts/coverage_summary.py cov.json --check         # exit 1 under a floor
    scripts/coverage_summary.py cov.json --write-floors  # floors = measured - 1

A "part" is a workspace crate (`crates/solidb-storage`) or a top-level module
of the `solidb` package (`src/server`, `src/scripting`, ...): the units the
cards of the testing effort (#1171) are cut along. The floors live in
`scripts/coverage_floors.txt`, one `<part> <percent>` per line; a part
missing from the file has no floor. Raise a floor when a part gains
coverage, never lower one to make a run pass without saying why in the
commit.
"""

import argparse
import json
import os
import sys
from collections import defaultdict

FLOORS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "coverage_floors.txt")

# Generated or test-only code that would only blur the figures.
SKIPPED = ("/tests/", "/benches/", "/examples/", "/fuzz/", "/benchmarks/", "/target/")


ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def relative(path):
    return os.path.relpath(path, ROOT)


def part_of(path):
    """The part a source file belongs to, or None when it is not ours."""
    rel = relative(path)
    if rel.startswith(".."):
        return None  # a dependency in ~/.cargo, or the toolchain
    if any(s in "/" + rel for s in SKIPPED):
        return None
    bits = rel.split("/")
    if bits[0] == "crates" and len(bits) > 2:
        return "crates/" + bits[1]
    if bits[0] in ("sdbql-core",):
        return bits[0]
    if bits[0] == "clients" and len(bits) > 1:
        return "clients/" + bits[1]
    if bits[0] == "src":
        if len(bits) > 2:
            return "src/" + bits[1]
        return "src (root files)"
    return None


def pct(covered, count):
    return 100.0 * covered / count if count else 100.0


def load(path):
    with open(path) as f:
        data = json.load(f)
    files = []
    for export in data["data"]:
        for entry in export["files"]:
            part = part_of(entry["filename"])
            if part is None:
                continue
            s = entry["summary"]
            files.append((part, entry["filename"], s))
    return files


def aggregate(files):
    parts = defaultdict(lambda: {"lines": [0, 0], "regions": [0, 0], "functions": [0, 0], "files": 0})
    for part, _, s in files:
        p = parts[part]
        p["files"] += 1
        for k in ("lines", "regions", "functions"):
            p[k][0] += s[k]["covered"]
            p[k][1] += s[k]["count"]
    return parts


def read_floors():
    floors = {}
    if os.path.exists(FLOORS):
        with open(FLOORS) as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if line:
                    name, value = line.rsplit(None, 1)
                    floors[name] = float(value)
    return floors


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("summary", help="cargo llvm-cov --json --summary-only output")
    ap.add_argument("--check", action="store_true", help="exit 1 when a part is under its floor")
    ap.add_argument("--write-floors", action="store_true", help="rewrite the floors at measured - 1")
    ap.add_argument("--worst", type=int, default=30, help="how many weak files to list")
    ap.add_argument("--root", help="the checkout the report was made in (default: this one)")
    args = ap.parse_args()
    if args.root:
        global ROOT
        ROOT = os.path.abspath(args.root)

    files = load(args.summary)
    parts = aggregate(files)
    floors = read_floors()

    total = [0, 0]
    out = ["## Coverage by part", "", "| Part | Files | Lines | Lines % | Regions % | Functions % | Floor |", "|---|---:|---:|---:|---:|---:|---:|"]
    failures = []
    for name in sorted(parts, key=lambda n: -parts[n]["lines"][1]):
        p = parts[name]
        lc, ln = p["lines"]
        total[0] += lc
        total[1] += ln
        line_pct = pct(lc, ln)
        floor = floors.get(name)
        mark = ""
        if floor is not None and line_pct + 1e-9 < floor:
            failures.append((name, line_pct, floor))
            mark = " ❌"
        out.append(
            f"| `{name}` | {p['files']} | {ln} | {line_pct:.1f}{mark} | {pct(*p['regions']):.1f} | "
            f"{pct(*p['functions']):.1f} | {'' if floor is None else f'{floor:.1f}'} |"
        )
    # `total` in the floors file is the floor of the whole (card #1246: 90).
    total_pct = pct(*total)
    total_floor = floors.get("total")
    total_mark = ""
    if total_floor is not None and total_pct + 1e-9 < total_floor:
        failures.append(("total", total_pct, total_floor))
        total_mark = " ❌"
    out.append(
        f"| **total** | {len(files)} | {total[1]} | **{total_pct:.1f}**{total_mark} | | | "
        f"{'' if total_floor is None else f'{total_floor:.1f}'} |"
    )

    # The files where an hour of tests buys the most: many uncovered lines.
    weak = sorted(files, key=lambda f: -(f[2]["lines"]["count"] - f[2]["lines"]["covered"]))
    out += ["", f"## The {args.worst} files with the most uncovered lines", "",
            "| File | Lines | Uncovered | Lines % |", "|---|---:|---:|---:|"]
    for part, path, s in weak[: args.worst]:
        rel = relative(path)
        l = s["lines"]
        out.append(f"| `{rel}` | {l['count']} | {l['count'] - l['covered']} | {pct(l['covered'], l['count']):.1f} |")

    print("\n".join(out))

    if args.write_floors:
        with open(FLOORS, "w") as f:
            f.write("# Line-coverage floors per part, checked by scripts/coverage_summary.py --check\n")
            f.write("# in the nightly workflow. Written at the measured figure minus one point.\n")
            f.write("# `total` is the whole, kept at 90 (card #1246) and never lowered.\n")
            f.write(f"total {max(90.0, floors.get('total', 0.0)):.1f}\n")
            for name in sorted(parts):
                f.write(f"{name} {max(0.0, pct(*parts[name]['lines']) - 1):.1f}\n")
        print(f"\nfloors written to {FLOORS}", file=sys.stderr)

    if args.check and failures:
        for name, got, floor in failures:
            print(f"::error title=coverage::{name} at {got:.1f}% is under its floor of {floor:.1f}%", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
