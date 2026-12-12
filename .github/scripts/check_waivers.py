"""Check RustSec policy without downloading dependencies (Python 3.11+)."""
import datetime
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def read(path):
    return tomllib.loads((ROOT / path).read_text())


def check(review, audit, deny, today):
    if not review["owner"].strip() or today > review["review_by"]:
        raise ValueError("RustSec exceptions need an owner and a current review")
    scope = review["scope"]
    ids = scope["shared"] + scope["lockfile_only"] + scope["benchmark_only"]
    if len(set(ids)) != len(ids):
        raise ValueError("Each RustSec ID must have a single scope")
    for name, actual, expected in [
        ("cargo-audit", audit, ids), ("cargo-deny", deny, scope["shared"])
    ]:
        if sorted(actual) != sorted(expected):
            raise ValueError(f"{name} exceptions differ from the review: {set(actual) ^ set(expected)}")


if __name__ == "__main__":
    check(read(".cargo/advisory-review.toml"),
          read(".cargo/audit.toml")["advisories"]["ignore"],
          read("deny.toml")["advisories"]["ignore"],
          datetime.datetime.now(datetime.timezone.utc).date())
