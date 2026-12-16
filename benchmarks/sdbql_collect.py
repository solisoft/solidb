"""Measure grouped reads and verify every result against independent Python totals.

python3 benchmarks/sdbql_collect.py --legacy /path/to/solidb-3.8.3
python3 benchmarks/sdbql_collect.py target/ci/solidb
"""
import argparse
import base64
from collections import Counter
import http.client
import json
import math
import os
import random
import secrets
import socket
import statistics
import subprocess
import tempfile
import time

PUSH = """LET groups = (
    FOR a IN remediation_actions FILTER a.scope IN @ids
    COLLECT status=a.status AGGREGATE n=COUNT(),h=SUM(a.hours),
    loads=PUSH(a.hours > 0 ? [a.scope,a.owner,a.hours] : null)
    RETURN {status,n,h,loads})
    LET loads = (FOR g IN groups FOR item IN REMOVE_VALUE(g.loads,null) RETURN item)
    RETURN {summary:(FOR g IN groups SORT g.status RETURN [g.status,g.n,g.h]),
    scopes:(FOR item IN loads COLLECT k=item[0] AGGREGATE h=SUM(item[2]) SORT h DESC,k ASC LIMIT 10 RETURN [k,h]),
    owners:(FOR item IN loads COLLECT k=item[1] AGGREGATE h=SUM(item[2]) SORT h DESC,k ASC LIMIT 10 RETURN [k,h])}"""
THREE = """RETURN {summary:(FOR a IN remediation_actions FILTER a.scope IN @ids
        COLLECT status=a.status AGGREGATE n=COUNT(),h=SUM(a.hours) SORT status RETURN [status,n,h]),
    scopes:(FOR a IN remediation_actions FILTER a.scope IN @ids AND a.hours > 0
        COLLECT k=a.scope AGGREGATE h=SUM(a.hours) SORT h DESC,k ASC LIMIT 10 RETURN [k,h]),
    owners:(FOR a IN remediation_actions FILTER a.scope IN @ids AND a.hours > 0
        COLLECT k=a.owner AGGREGATE h=SUM(a.hours) SORT h DESC,k ASC LIMIT 10 RETURN [k,h])}"""
KEYED = """FOR a IN remediation_actions FILTER a.scope IN @ids
    COLLECT AGGREGATE counts=SUM_BY_KEY(a.status,1), hours=SUM_BY_KEY(a.status,a.hours),
        scopes=SUM_BY_KEY(a.scope,a.hours > 0 ? a.hours : null),
        owners=SUM_BY_KEY(a.owner,a.hours > 0 ? a.hours : null)
    RETURN {summary:(FOR c IN counts FOR h IN hours FILTER c.key == h.key
                     SORT c.key RETURN [c.key,c.amount,h.amount]),
        scopes:(FOR v IN scopes SORT v.amount DESC,v.key ASC LIMIT 10 RETURN [v.key,v.amount]),
        owners:(FOR v IN owners SORT v.amount DESC,v.key ASC LIMIT 10 RETURN [v.key,v.amount])}"""


def encode(value):
    return json.dumps(value, separators=(",", ":")).encode()


def request(query, **binds):
    return encode(dict(query=query, bindVars=binds, cache=False, batchSize=10))


def top(totals, keys):
    ordered = sorted(keys, key=lambda k: (-totals[k], k))
    return [[k, totals[k]] for k in ordered[:10]]


def run(conn, password, args):
    auth = base64.b64encode(("admin:" + password).encode()).decode()
    headers = {"Authorization": "Basic " + auth, "Content-Type": "application/json"}

    def post(path, body):
        conn.request("POST", "/_api/database" + path, body, headers)
        response = conn.getresponse()
        data = response.read()
        if response.status >= 400:
            raise RuntimeError(response.status, data[:300])
        return json.loads(data)

    def sql(body):
        data = post("/xl/cursor", body)
        if data["cached"] or data.get("hasMore"):
            raise ValueError("Cached or partial result")
        return data

    post("", encode({"name": "xl"}))
    post("/xl/collection", encode({"name": "remediation_actions"}))
    ids = [f"xl20-P{i:06}" for i in range(1, 42261)]
    statuses = ["open", "late", "closed", "pending"]
    scopes, owners, counts, hours = Counter(), Counter(), Counter(), Counter()
    for start in range(0, 408000, 4000):
        batch = []
        for i in range(start, start + 4000):
            scope, status, owner, h = ids[i % len(ids)], statuses[i % 4], i % 400, i % 8
            batch.append(dict(scope=scope, status=status, owner=owner, hours=h))
            counts[status] += 1
            hours[status] += h
            scopes[scope] += h
            if h:
                owners[owner] += h
        query = "FOR item IN @rows INSERT item INTO remediation_actions"
        if sql(request(query, rows=batch))["inserted"] != len(batch):
            raise ValueError("Partial load")

    summary = [[s, counts[s], hours[s]] for s in sorted(statuses)]
    high = top(scopes, ids)
    expected = [dict(summary=summary, scopes=high, owners=top(owners, owners))]
    base = "FOR a IN remediation_actions FILTER a.scope IN @ids "
    status = "COLLECT status=a.status AGGREGATE n=COUNT(),h=SUM(a.hours) SORT status RETURN [status,n,h]"
    group = "COLLECT scope=a.scope AGGREGATE h=SUM(a.hours) "
    rank = "SORT h DESC,scope ASC LIMIT 10 RETURN [scope,h]"
    cases = {
        "status": (request(base + status, ids=ids), summary),
        "scope": (request(base + group + "LIMIT 10 RETURN [scope,h]", ids=ids),
                  [[k, scopes[k]] for k in ids[:10]]),
        "top": (request(base + group + rank, ids=ids), high),
        "top_10pct": (request(base + group + rank, ids=ids[::10]), top(scopes, ids[::10])),
        "push": (request(PUSH, ids=ids), expected),
        "three": (request(THREE, ids=ids), expected),
    }
    if not args.legacy:
        cases["keyed"] = (request(KEYED, ids=ids), expected)
    if args.only:
        cases = {name: cases[name] for name in args.only}

    samples = {name: [] for name in cases}
    rng = random.Random(3011)
    for iteration in range(1 + args.runs):
        order = list(cases)
        rng.shuffle(order)
        for name in order:
            body, reference = cases[name]
            start = time.perf_counter_ns()
            data = sql(body)
            elapsed = (time.perf_counter_ns() - start) / 1e6
            if data["result"] != reference:
                raise ValueError(name, data["result"], reference)
            if iteration:
                samples[name].append((data["executionTimeMs"], elapsed))
    print(args.runs, "runs, engine median/p95 and local HTTP median/p95 in ms")
    for name, rows in samples.items():
        stats = [stat for values in zip(*rows)
                 for stat in (statistics.median(values), sorted(values)[math.ceil(.95 * len(values)) - 1])]
        print(name, *(f"{value:.3f}" for value in stats))
    if args.plans:
        for name, (body, _) in cases.items():
            plan = post("/xl/explain", encode(dict(json.loads(body), analyze=True)))
            for note in plan["warnings"]:
                if "COLLECT folded" in note:
                    print(name, note)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--legacy", action="store_true", help="skip SUM_BY_KEY on older binaries")
    parser.add_argument("--only", nargs="+", help="case names, e.g. scope top")
    parser.add_argument("--plans", action="store_true", help="analyze scans after timing them")
    parser.add_argument("--runs", type=int, default=21)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    password = secrets.token_hex(18)
    with tempfile.TemporaryDirectory() as tmp:
        server = subprocess.Popen(
            [args.binary, "--port", str(port), "--host", "127.0.0.1", "--data-dir", tmp],
            env=dict(os.environ, SOLIDB_ADMIN_PASSWORD=password),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        try:
            for _ in range(100):
                try:
                    conn.connect()
                    break
                except OSError:
                    time.sleep(.1)
            run(conn, password, args)
        finally:
            conn.close()
            server.terminate()
            server.wait(timeout=20)


if __name__ == "__main__":
    main()
