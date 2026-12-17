"""Verify opt-in request counters and compare local builds on the same workload.

python3 benchmarks/query_counters.py target/ci/solidb --client
python3 benchmarks/query_counters.py target/ci/solidb --before /path/to/solidb-3.8.4 --runs 31
"""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import http.client
import json
import math
import os
from pathlib import Path
import random
import secrets
import socket
import statistics
import subprocess
import tempfile
import time

DB = "/_api/database/bench"
SUM = "FOR a IN items COLLECT AGGREGATE n=SUM(a.amount) RETURN n"
POINT = "FOR a IN items FILTER a._key=='d7' RETURN a.amount"


class Server:
    def __init__(self, port, password, process):
        self.port = port
        self.password = password
        self.process = process
        self.conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        auth = base64.b64encode(("admin:" + password).encode()).decode()
        self.headers = {"Content-Type": "application/json", "Authorization": "Basic " + auth}

    def request(self, path, body, method="POST", headers=None):
        self.conn.request(method, path, body, self.headers if not headers else self.headers | headers)
        res = self.conn.getresponse()
        payload = res.read()
        if res.status >= 400:
            raise RuntimeError(res.status, payload[:300])
        return (json.loads(payload) if payload else None), len(payload)

    def call(self, path, **params):
        return self.request(path, json.dumps(params).encode())[0]

    def query(self, query, profile=True, **opts):
        return self.call(DB + "/cursor", query=query, **settings(profile), **opts)

    def load(self, count):
        self.call("/_api/database", name="bench")
        self.call(DB + "/collection", name="items")
        for offset in range(0, count, 4000):
            rows = [{"_key": f"d{i}", "amount": 1, "bucket": i % 23}
                    for i in range(offset, min(offset + 4000, count))]
            inserted = self.query("FOR r IN @rows INSERT r INTO items", False, bindVars={"rows": rows})
            assert inserted["inserted"] == len(rows)

    def client_test(self, legacy):
        env = dict(os.environ, SOLIDB_TEST_PORT=str(self.port), SOLIDB_TEST_PASSWORD=self.password)
        if legacy:
            env["SOLIDB_TEST_LEGACY"] = "1"
        subprocess.run(["cargo", "test", "--locked", "--profile", "ci", "-p", "solidb-client",
                        "--test", "query_stats", "--", "--ignored", "live_query_stats"],
                       env=env, check=True)


def settings(profile):
    return {"profile": "counters"} if profile else {}


@contextmanager
def serve(binary, metrics=False, stderr=None, *, extra_args=(), rows=400000):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    password = secrets.token_hex(18)
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(os.environ, SOLIDB_ADMIN_PASSWORD=password)
        if stderr:
            env["MALLOC_CONF"] = "stats_print:true,stats_print_opts:J"
        proc = subprocess.Popen(
            [binary, "--port", str(port), "--host", "127.0.0.1", "--data-dir", tmp]
            + (["--metrics"] if metrics else []) + list(extra_args),
            env=env, stdout=subprocess.DEVNULL, stderr=stderr or subprocess.DEVNULL)
        db = Server(port, password, proc)
        try:
            for _ in range(100):
                try:
                    db.conn.connect()
                    break
                except OSError:
                    time.sleep(.1)
            db.load(100 if stderr else rows)
            db.conn.close()
            yield db
        finally:
            db.conn.close()
            proc.terminate()
            proc.wait(timeout=20)


def verify(db):
    def check(response, scanned, returned, hit=False):
        stats = response["stats"]
        assert stats["version"] == 1 and stats["cache_hit"] is hit, stats
        assert stats.get("documents_scanned") == scanned, (stats, scanned)
        assert stats["documents_returned"] == returned, stats

    assert "stats" not in db.query("RETURN 1", False)
    check(db.query("RETURN 1", cache=False), 0, 1)
    check(db.query("FOR a IN [] RETURN a"), 0, 0)
    check(db.query("FOR a IN items FILTER a.amount < 0 RETURN 1"), 400000, 0)
    check(db.query(POINT, cache=False), 1, 1)
    check(db.query("FOR a IN items FILTER a._key=='absent' RETURN a"), 0, 0)
    check(db.query("FOR k IN ['d7','d8','d7'] RETURN DOCUMENT('items', k)"), 3, 3)
    join = "FOR k IN ['d7','d8','d7'] FOR i IN items FILTER i._key == k RETURN i.amount"
    check(db.query(join, cache=False), 3, 3)
    literal = "private-literal"
    empty = db.query(f"FOR i IN items FILTER i._key == '{literal}' RETURN i", cache=False)
    check(empty, 0, 0)
    assert literal not in json.dumps(empty["stats"])
    for cache, hit in [(True, False), (True, True), (False, False)]:
        result = db.query(SUM, cache=cache)
        assert result["result"] == [400000]
        check(result, 0 if hit else 400000, 1, hit)
    for hit in (False, True):
        result = db.query("FOR a IN items LIMIT 2103 RETURN a.amount", batchSize=1000)
        check(result, 0 if hit else 2103, 2103, hit)
        assert len(result["result"]) == 1000 and result["has_more"]
        for n in (1000, 103):
            result, _ = db.request("/_api/cursor/" + result["id"], b"", "PUT")
            assert "stats" not in result and len(result["result"]) == n
        assert not result["has_more"]

    tx = db.call(DB + "/transaction/begin", isolationLevel="repeatable_read")["id"]
    path = DB + "/transaction/" + tx
    check(db.call(path + "/query", query=SUM, profile="counters"), 400000, 1)
    result, _ = db.request(DB + "/cursor", json.dumps(dict(query=POINT, profile="counters")).encode(),
                           headers={"X-Transaction-ID": tx})
    check(result, 1, 1)
    insert = "INSERT {_key:'pending',amount:2} INTO items"
    result, _ = db.request(DB + "/cursor", json.dumps(dict(query=insert, profile="counters")).encode(),
                           headers={"X-Transaction-ID": tx})
    check(result, None, 1)
    assert result["result"][0]["mutationCount"] == 1
    result = db.call(path + "/query", query="RETURN DOCUMENT('items', 'pending').amount",
                     profile="counters")
    check(result, 1, 1)
    assert result["result"] == [2]
    db.request(path + "/rollback", b"")
    check(db.query("FOR i IN items FILTER i._key == 'pending' RETURN i"), 0, 0)
    db.call(DB + "/collection", name="events")
    write = db.query("INSERT {_key:'once'} INTO events RETURN NEW._key")
    check(write, None, 1)
    assert write["result"] == ["once"]
    assert db.query("FOR e IN events RETURN e._key", False)["result"] == ["once"]

    def concurrent(profile):
        local = Server(db.port, db.password, db.process)
        try:
            response = local.query(SUM, profile, cache=False)
            if profile:
                check(response, 400000, 1)
            else:
                assert "stats" not in response
        finally:
            local.conn.close()

    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(concurrent, [True, False, False, True] * 2))
    print("Counter checks passed", flush=True)


def cpu_ns(proc):
    """CPU time of the server workers on Linux. Sample between blocks."""
    total = 0
    for stats in Path(f"/proc/{proc.pid}/task").glob("*/schedstat"):
        try:
            total += int(stats.read_text().split()[0])
        except FileNotFoundError:
            pass
    return total


def measure(previous, plain, current, runs):
    current.conn.close()
    plain.conn.close()
    variants = [("default", plain, False), ("enabled", current, False),
                ("profiled", current, True)]
    if previous:
        variants.insert(0, ("baseline", previous, False))
    rand = random.Random(42)
    print("case,mode,requests,p50_us,p95_us,cpu_us,body_bytes", flush=True)
    for name, query, cache, block in [
        ("point", POINT, False, 200),
        ("hit", POINT, True, 200),
        ("sum", SUM, False, 1),
        ("filter", "FOR a IN items FILTER a.bucket==5 COLLECT WITH COUNT INTO n RETURN n", False, 1),
    ]:
        samples = {mode: [] for mode, _, _ in variants}
        cpu = {mode: [] for mode, _, _ in variants}
        sizes = {mode: [] for mode, _, _ in variants}
        for i in range(-3, runs):
            rand.shuffle(variants)
            for mode, db, profile in variants:
                body = json.dumps(dict(query=query, cache=cache, **settings(profile))).encode()
                before = cpu_ns(db.process)
                start = time.perf_counter_ns()
                for _ in range(block):
                    response, size = db.request(DB + "/cursor", body)
                elapsed = time.perf_counter_ns() - start
                used = cpu_ns(db.process) - before
                assert ("stats" in response) == profile and response.get("cached", False) == cache
                if i >= 0:
                    samples[mode].append(elapsed / (1000 * block))
                    if used > 0:
                        cpu[mode].append(used / (1000 * block))
                    sizes[mode].append(size)
        for mode, times in samples.items():
            p95 = sorted(times)[math.ceil(.95 * runs) - 1]
            use = statistics.median(cpu[mode]) if cpu[mode] else float("nan")
            print(f"{name},{mode},{runs * block},{statistics.median(times):.2f},"
                  f"{p95:.2f},{use:.2f},{statistics.median(sizes[mode])}", flush=True)


def allocations(binary, metrics, profile, n):
    # Subtract identical startup, data load and warmup in a second process.
    # jemalloc's nrequests includes all threads, including background jobs.
    def requests(count):
        with tempfile.TemporaryFile() as log:
            with serve(binary, metrics, log) as db:
                body = json.dumps(dict(query=POINT, cache=False, **settings(profile))).encode()
                for _ in range(200 + count):
                    response, _ = db.request(DB + "/cursor", body)
                assert ("stats" in response) == profile
            log.seek(0)
            data = log.read()
            start = data.rindex(b'{"jemalloc":')
            stats = json.JSONDecoder().raw_decode(data[start:].decode())[0]
            merged = stats["jemalloc"]["stats.arenas"]["merged"]
            return merged["small"]["nrequests"] + merged["large"]["nrequests"]

    return (requests(n) - requests(0)) / n


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--before")
    parser.add_argument("--client", action="store_true")
    parser.add_argument("--runs", type=int, default=0)
    parser.add_argument("--allocations", type=int, default=0, help="sample jemalloc on point reads")
    args = parser.parse_args()
    if args.allocations:
        for label, binary, metrics, profile in [
            ("baseline", args.before, False, False),
            ("default", args.binary, False, False),
            ("enabled", args.binary, True, False),
            ("profiled", args.binary, True, True),
        ]:
            if binary:
                result = allocations(binary, metrics, profile, args.allocations)
                print(f"{label} {result:.2f} allocation requests per point read", flush=True)
        return
    with ExitStack() as stack:
        current = stack.enter_context(serve(args.binary, metrics=True))
        verify(current)
        if args.client:
            current.client_test(False)
        plain = stack.enter_context(serve(args.binary))
        assert "stats" not in plain.query(SUM, cache=False)
        assert "stats" not in plain.query(SUM, cache=True)
        assert "stats" not in plain.query(SUM, cache=True)
        tx = plain.call(DB + "/transaction/begin", isolationLevel="repeatable_read")["id"]
        path = DB + "/transaction/" + tx
        assert "stats" not in plain.call(path + "/query", query=POINT, profile="counters")
        plain.request(path + "/rollback", b"")
        if args.client:
            plain.client_test(True)
        previous = stack.enter_context(serve(args.before)) if args.before else None
        if previous and args.client:
            previous.client_test(True)
        if args.runs:
            measure(previous, plain, current, args.runs)
            if args.client:
                servers = {"default": plain, "enabled": current, "profiled": current}
                if previous:
                    servers["baseline"] = previous
                targets = [(name, db.port, db.password) for name, db in servers.items()]
                env = dict(os.environ, SOLIDB_BENCH_TARGETS=json.dumps(targets),
                           SOLIDB_BENCH_RUNS=str(args.runs))
                subprocess.run(["cargo", "test", "--locked", "--profile", "ci", "-p",
                                "solidb-client", "--test", "query_stats", "--", "--ignored",
                                "native_timings", "--nocapture"], env=env, check=True)


if __name__ == "__main__":
    main()
