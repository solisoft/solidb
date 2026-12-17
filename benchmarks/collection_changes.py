"""Measure server writes with a watched collection. Both builds use the same fixture.

python3 -B benchmarks/collection_changes.py /path/to/previous target/ci/solidb
"""
from contextlib import ExitStack
from time import perf_counter_ns
import sys

from query_counters import serve


def revision(db):
    return db.query("RETURN COLLECTION_REVISION('items')", False, cache=False)["result"][0]


def delta(db, since):
    return db.query("RETURN COLLECTION_CHANGES(@c, @r)", False,
                    bindVars={"c": "items", "r": since}, cache=True)["result"][0]


def verify_large(candidate):
    with serve(candidate, metrics=True, extra_args=["--change-history", "10000"]) as db:
        since = revision(db)
        db.query("UPDATE 'd7' WITH {amount: 2} IN items", False)
        db.query("REMOVE 'd12' IN items", False)
        db.query("INSERT {_key:'added', amount: 1} INTO items", False)
        samples = []
        for i in range(24):
            response = db.query("RETURN COLLECTION_CHANGES(@c, @r)",
                                bindVars={"c": "items", "r": since}, cache=True)
            stats = response["stats"]
            assert not stats["cache_hit"] and stats["documents_scanned"] == 0
            assert response["result"] == [{
                "revision": revision(db), "inserted": ["added"], "updated": ["d7"],
                "deleted": ["d12"], "reset_required": False,
            }]
            if i >= 3:
                samples.append(stats["execution_time_ms"] * 1000)
        samples.sort()
        print(f"400k rows, 3 keys: median {samples[10]:.2f} p95 {samples[19]:.2f} us")


def main(before, candidate):
    with ExitStack() as stack:
        servers = [
            stack.enter_context(serve(before, rows=0)),
            stack.enter_context(serve(candidate, rows=0)),
            stack.enter_context(serve(candidate, rows=0, extra_args=["--change-history", "10000"])),
        ]
        for db in servers:
            revision(db)
        watched = servers[-1]
        for size in (1, 500):
            samples = [[], [], []]
            for i in range(24):
                rows = [{"_key": f"k{size}-{i}-{j}", "v": j} for j in range(size)]
                first = revision(watched)
                assert delta(watched, first)["inserted"] == []
                for j in range(3):
                    index = (i+j) % 3
                    start = perf_counter_ns()
                    response = servers[index].query("FOR r IN @rows INSERT r INTO items",
                                                    False, cache=False, bindVars={"rows": rows})
                    elapsed = perf_counter_ns() - start
                    assert response["inserted"] == size
                    if i >= 3:
                        samples[index].append(elapsed / 1000 / size)
                result = delta(watched, first)
                assert result["revision"] == revision(watched)
                assert not result["reset_required"]
                assert result["inserted"] == sorted(row["_key"] for row in rows)
                assert not result["updated"] and not result["deleted"]
            for name, times in zip(("before", "off", "on"), samples):
                times.sort()
                print(f"{size} {name} median {times[10]:.2f} p95 {times[19]:.2f} us/document")


if __name__ == "__main__":
    main(*sys.argv[1:])
    verify_large(sys.argv[2])
