#!/usr/bin/env python3
"""Reading fields during a scan: what a row of a few fields costs over a key.

A Soli app lists one customer's actions: 20 rows a page, with counts by
status and filter facets, from one SDBQL query that, for each of the
customer's documents, checks filters and builds a row of a dozen fields.
At 40,000 actions it took 650 to 750 ms, of which the scan alone, with
three fields, 200 to 290 ms; returning only the key took about 40 ms.

`actions` holds 40,000 documents of about 1 KB, all of customer "c1",
shaped like the app's actions (nested `listing` with search texts and
names, `translated_fields`, `tasks`), no index. The queries are those of the
report, each scan wrapped in `LET r = (…) RETURN LENGTH(r)` so that no
transfer is timed:

    count     FOR d IN actions FILTER d.customer_id == "c1"
                COLLECT WITH COUNT INTO n RETURN n
    range     40,000 objects built from FOR i IN 1..N, no collection read
    key       … RETURN d._key
    fields3   … RETURN {k: d._key, s: d.status, t: d.listing.sort_identifier}
    row12     … 3 LETs (one `LET f = d.listing ?? {}`) + an object of 12 fields
    page      3-field rows, then FILTER + SORT + SLICE of 20

Every timing is the server's `executionTimeMs`, median of the runs, through
POST /_api/database/scanbench/cursor with "cache": false; the answer must
say "cached": false, and each result is checked against what the generator
knows.

    python3 benchmarks/scan_fields.py --solidb target/release/solidb
    python3 benchmarks/scan_fields.py --solidb … --only key,fields3 --runs 10
    python3 benchmarks/scan_fields.py --solidb … --json out.json
    python3 benchmarks/scan_fields.py --solidb … --spin fields3 --seconds 30
        (runs one query in a loop and prints the server's pid, for a profiler)

Only the standard library is used.

Figures (median server time, solidb --dev, Linux workstation, 2026-12-10):

                                     3.6.1    with scan projection by path
    count (COLLECT WITH COUNT)        11.6    10.9 ms
    40k objects, no collection read   17.9    15.6
    scan, RETURN d._key               49.0    44.6
    scan, RETURN 3 fields            116.9    70.6
    scan, 3 LETs + 12-field object   292.3   178.4
    same, then SORT + SLICE 20       244.3   128.4
"""

import argparse
import base64
import http.client
import json
import os
import shutil
import signal
import statistics
import subprocess
import tempfile
import time

DB = "scanbench"

INSERT = """FOR i IN @from..@to INSERT {
  _key: CONCAT("a", i), customer_id: "c1", perimeter_id: CONCAT("p", i % 8000), manager_id: CONCAT("u", i % 300),
  status: ["TO_PLAN","PLANNED","ONGOING","TO_REVIEW","DONE","CANCELLED"][i % 6], priority: i % 4,
  date_start: "2026-01-01", target_date: "2026-12-31", plan_ids: [CONCAT("pl", i % 50)], label_ids: [], groups: {},
  name: CONCAT("Action number ", i), identifier: CONCAT("AC", i),
  translated_fields: {name: {fr: CONCAT("Action numéro ", i), en: CONCAT("Action number ", i)}},
  tasks: [{name: "task one", done: false}, {name: "task two", done: true}],
  listing: {completion: i % 101, overspent: false, kind: "ACTION", workload: i % 13, cost: i % 7,
    sort_identifier: CONCAT("ac", i), sort_names: {fr: CONCAT("action numéro ", i), en: CONCAT("action number ", i)},
    search: {fr: CONCAT("ac", i, " action numéro ", i, " perimetre ", i % 8000), en: CONCAT("ac", i, " action number ", i)}}
} INTO actions"""

SCAN = 'FOR d IN actions FILTER d.customer_id == "c1"'
QUERIES = {
    "count": SCAN + " COLLECT WITH COUNT INTO n RETURN n",
    "range": 'LET r = (FOR i IN 1..@n RETURN {k: TO_STRING(i), s: "ONGOING", t: "x"}) RETURN LENGTH(r)',
    "key": "LET r = (" + SCAN + " RETURN d._key) RETURN LENGTH(r)",
    "fields3": "LET r = (" + SCAN
    + " RETURN {k: d._key, s: d.status, t: d.listing.sort_identifier}) RETURN LENGTH(r)",
    "row12": "LET r = (" + SCAN + """
  LET f = d.listing ?? {} LET late = d.target_date != null AND d.target_date < "2026-06-01"
  LET v = f.sort_identifier == "" ? null : f.sort_identifier
  RETURN {k: d._key, s: d.status, p: d.priority, pe: d.perimeter_id, m: d.manager_id, a: late,
          kd: f.kind, l: d.label_ids ?? [], pl: d.plan_ids ?? [], f: v == null ? 1 : 0, v: v,
          t: f.sort_identifier}) RETURN LENGTH(r)""",
    "page": "LET r = (" + SCAN + """ LET f = d.listing ?? {}
  RETURN {k: d._key, s: d.status, v: f.sort_identifier})
LET shown = (FOR x IN r FILTER x.s IN ["TO_PLAN","PLANNED","ONGOING","TO_REVIEW"] SORT x.v RETURN x.k)
RETURN {n: LENGTH(shown), page: SLICE(shown, 80, 20)}""",
}
LABELS = {
    "count": "count (COLLECT WITH COUNT)",
    "range": "40k objects, no collection read",
    "key": "scan, RETURN d._key",
    "fields3": "scan, RETURN 3 fields",
    "row12": "scan, 3 LETs + 12-field object",
    "page": "same, then SORT + SLICE 20",
}


class Server:
    """A throwaway solidb on its own data directory."""

    def __init__(self, binary, port, data_dir):
        self.port = port
        env = dict(os.environ, SOLIDB_ADMIN_PASSWORD="bench-password")
        self.log = open(os.path.join(data_dir, "server.log"), "w")
        self.process = subprocess.Popen(
            [binary, "--host", "127.0.0.1", "--port", str(port), "--dev",
             "--data-dir", os.path.join(data_dir, "data")],
            env=env, stdout=self.log, stderr=subprocess.STDOUT, cwd=data_dir)
        self.auth = "Basic " + base64.b64encode(b"admin:bench-password").decode()
        self.connection = None
        for _ in range(240):
            if self.process.poll() is not None:
                raise SystemExit(f"the server exited: see {data_dir}/server.log")
            try:
                status, _ = self.call("GET", "/_api/health")
                if status == 200:
                    return
            except OSError:
                pass
            time.sleep(0.25)
        raise SystemExit("the server never answered")

    def call(self, method, path, body=None, timeout=3600):
        payload = None if body is None else json.dumps(body).encode()
        headers = {"Authorization": self.auth, "Content-Type": "application/json"}
        for attempt in (0, 1):
            if self.connection is None:
                self.connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
            try:
                self.connection.request(method, path, body=payload, headers=headers)
                response = self.connection.getresponse()
                raw = response.read()
                break
            except (http.client.HTTPException, OSError):
                self.connection.close()
                self.connection = None
                if attempt:
                    raise
        try:
            return response.status, json.loads(raw) if raw else None
        except ValueError:
            return response.status, raw.decode(errors="replace")

    def ok(self, method, path, body=None):
        status, answer = self.call(method, path, body)
        if status >= 300:
            raise SystemExit(f"{method} {path} -> {status}: {answer}")
        return answer

    def query(self, text, binds=None):
        """Runs a query; returns (rows, seconds). The answer must not be cached."""
        body = {"query": text, "bindVars": binds or {}, "batchSize": 1_000_000, "cache": False}
        answer = self.ok("POST", f"/_api/database/{DB}/cursor", body)
        if answer.get("cached"):
            raise SystemExit(f"answered from the query cache: {text[:60]!r}")
        if answer.get("has_more"):
            raise SystemExit(f"more than one batch: {text[:60]!r}")
        return answer.get("result"), answer.get("executionTimeMs", 0.0) / 1000

    def stop(self):
        if self.process.poll() is not None:
            return
        if self.connection is not None:
            self.connection.close()
        self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(timeout=60)
        except subprocess.TimeoutExpired:
            self.process.kill()
        self.log.close()


def setup(server, count, batch=10_000):
    server.ok("POST", "/_api/database", {"name": DB})
    server.ok("POST", f"/_api/database/{DB}/collection", {"name": "actions"})
    start = time.perf_counter()
    for at in range(1, count + 1, batch):
        server.query(INSERT, {"from": at, "to": min(at + batch - 1, count)})
    load = time.perf_counter() - start
    rows, _ = server.query("RETURN COLLECTION_COUNT('actions')")
    if rows != [count]:
        raise SystemExit(f"loaded {rows}, not {count}")
    return {"load_s": load}


def expected(name, n):
    """What each query answers over n documents, as the generator made them."""
    if name in ("count", "range", "key", "fields3", "row12"):
        return [n]
    # status i % 6: the first four statuses are shown; sorted by "ac<i>" as text.
    shown = sorted((f"ac{i}", f"a{i}") for i in range(1, n + 1) if i % 6 < 4)
    return [{"n": len(shown), "page": [k for _, k in shown[80:100]]}]


def bench(server, name, n, runs):
    binds = {"n": n} if name == "range" else {}
    rows, _ = server.query(QUERIES[name], binds)  # warm-up, checked
    if rows != expected(name, n):
        raise SystemExit(f"{name}: wrong result {json.dumps(rows)[:200]}")
    return [server.query(QUERIES[name], binds)[1] for _ in range(runs)]


def spin(server, name, n, seconds):
    print(f"server pid {server.process.pid}: running {name} for {seconds} s", flush=True)
    binds = {"n": n} if name == "range" else {}
    end = time.time() + seconds
    runs = 0
    while time.time() < end:
        server.query(QUERIES[name], binds)
        runs += 1
    print(f"{runs} runs")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--solidb", required=True, help="the solidb binary")
    parser.add_argument("--port", type=int, default=16746)
    parser.add_argument("--docs", type=int, default=40_000)
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--only", default="", help=", ".join(QUERIES) + " (comma separated)")
    parser.add_argument("--spin", default="", help="run one query in a loop, for a profiler")
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--json", default="", help="write the figures there")
    parser.add_argument("--tmp", default=None,
                        help="where the throwaway data directory is made (default: the system's)")
    args = parser.parse_args()

    data_dir = tempfile.mkdtemp(prefix="solidb-scanbench-", dir=args.tmp)
    server = Server(os.path.abspath(args.solidb), args.port, data_dir)
    figures = {}
    try:
        figures.update(setup(server, args.docs))
        print(f"{args.docs} documents loaded in {figures['load_s']:.1f} s", flush=True)
        if args.spin:
            spin(server, args.spin, args.docs, args.seconds)
            return
        only = [name for name in args.only.split(",") if name] or list(QUERIES)
        for name in only:
            times = bench(server, name, args.docs, args.runs)
            figures[name] = {"median_ms": statistics.median(times) * 1000,
                             "runs_ms": [t * 1000 for t in times]}
            print(f"{LABELS[name]:34} {figures[name]['median_ms']:8.1f} ms   "
                  f"(min {min(times) * 1000:.1f}, max {max(times) * 1000:.1f}, "
                  f"{len(times)} runs)", flush=True)
        print("every result checked")
    finally:
        server.stop()
        shutil.rmtree(data_dir, ignore_errors=True)
    if args.json:
        with open(args.json, "w") as out:
            json.dump(figures, out, indent=2)


if __name__ == "__main__":
    main()
