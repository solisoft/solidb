"""The shared conformance cases (../../conformance/cases.json, card #1233),
replayed through this SDK. One line per case; exit status 1 when one fails.

    SOLIDB_PORT=6745 python3 tests/conformance.py
"""
import json
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

from solidb import Client  # noqa: E402

HOST = os.environ.get("SOLIDB_HOST", "127.0.0.1")
PORT = int(os.environ.get("SOLIDB_PORT", "6745"))
USER = os.environ.get("SOLIDB_USER", "admin")
PASSWORD = os.environ.get("SOLIDB_PASSWORD", "admin")
CASES = os.environ.get("SOLIDB_CASES") or os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "..", "..", "conformance", "cases.json"
)


def _num(x):
    return isinstance(x, (int, float)) and not isinstance(x, bool)


def same(a, b):
    """Equal by value: numbers by value (1 == 1.0, ints exact), bools only
    against bools, lists in order, objects key by key."""
    if _num(a) and _num(b):
        return a == b
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a == b
    if isinstance(a, (list, tuple)) or isinstance(b, (list, tuple)):
        return (isinstance(a, (list, tuple)) and isinstance(b, (list, tuple))
                and len(a) == len(b) and all(same(x, y) for x, y in zip(a, b)))
    if isinstance(a, dict) or isinstance(b, dict):
        return (isinstance(a, dict) and isinstance(b, dict)
                and set(a) == set(b) and all(same(a[k], b[k]) for k in a))
    return type(a) is type(b) and a == b


def contains(got, expected):
    """Every field of `expected` is in `got`, with the same value."""
    return isinstance(got, dict) and all(k in got and same(got[k], v) for k, v in expected.items())


def show(v):
    return json.dumps(v, default=repr)


def run_step(client, db, step, tx):
    op = step["op"]
    if op == "create_collection":
        return client.create_collection(db, step["collection"])
    if op == "insert":
        return client.insert(db, step["collection"], step["doc"])
    if op == "get":
        return client.get(db, step["collection"], step["key"])
    if op == "update":
        return client.update(db, step["collection"], step["key"], step["doc"], merge=True)
    if op == "delete":
        return client.delete(db, step["collection"], step["key"])
    if op == "query":
        return client.query(db, step["sdbql"], step.get("bind_vars") or {})
    if op == "create_index":
        return client.create_index(db, step["collection"], step["name"], step["fields"],
                                   unique=bool(step.get("unique")))
    if op == "begin":
        tx["id"] = client.begin_transaction(db)
        return None
    if op == "commit":
        client.commit_transaction(tx["id"])
        tx["id"] = None
        return None
    if op == "rollback":
        client.rollback_transaction(tx["id"])
        tx["id"] = None
        return None
    if op == "auth":
        other = Client(HOST, PORT)
        other.connect()
        try:
            other.auth("_system", step["user"], step["password"])
        finally:
            other.close()
        return None
    raise ValueError(f"unknown op {op}")


def judge(step, got):
    """Why `got` does not answer `step`, or None."""
    if "expect" in step and not contains(got, step["expect"]):
        return f"got {show(got)}, expected at least {show(step['expect'])}"
    if "expect_rows" in step and not same(got, step["expect_rows"]):
        return f"got rows {show(got)}, expected {show(step['expect_rows'])}"
    if "expect_count" in step:
        if not isinstance(got, list) or len(got) != step["expect_count"]:
            n = len(got) if isinstance(got, list) else show(got)
            return f"got {n} row(s), expected {step['expect_count']}"
        if "expect_first" in step and not same(got[0], step["expect_first"]):
            return f"first row {show(got[0])}, expected {show(step['expect_first'])}"
        if "expect_last" in step and not same(got[-1], step["expect_last"]):
            return f"last row {show(got[-1])}, expected {show(step['expect_last'])}"
    return None


def run_case(case):
    client = Client(HOST, PORT)
    client.connect()
    db = f"conformance_python_{case['name']}"
    try:
        client.auth("_system", USER, PASSWORD)
        try:
            client.delete_database(db)
        except Exception:
            pass  # not there yet
        client.create_database(db)
        tx = {"id": None}
        for i, step in enumerate(case["steps"], 1):
            op = step["op"]
            try:
                got = run_step(client, db, step, tx)
            except Exception as e:
                message = str(e)
                if "error" in step and step["error"].lower() in message.lower():
                    continue
                if "error" in step:
                    return f"step {i} ({op}): error \"{message}\" does not say \"{step['error']}\""
                return f"step {i} ({op}): failed: {message}"
            if "error" in step:
                return f"step {i} ({op}): answered {show(got)}, expected an error saying \"{step['error']}\""
            why = judge(step, got)
            if why:
                return f"step {i} ({op}): {why}"
        return None
    finally:
        try:
            client.delete_database(db)
        except Exception:
            pass  # left for the next run to drop
        client.close()


def main():
    with open(CASES, encoding="utf-8") as f:
        cases = json.load(f)["cases"]  # Python ints stay exact past 2^53
    failed = 0
    for case in cases:
        try:
            why = run_case(case)
        except Exception as e:
            why = f"crashed: {type(e).__name__}: {e}"
        if why:
            failed += 1
            print(f"FAIL {case['name']}: {why}", flush=True)
        else:
            print(f"ok {case['name']}", flush=True)
    print(f"{len(cases) - failed} of {len(cases)} conformance case(s) pass")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
