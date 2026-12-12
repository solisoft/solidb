"""Compare two local SoliDB binaries: python3 benchmarks/sdbql_38.py BEFORE AFTER."""
import base64
import json
import os
import random
import secrets
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request


def suite(binary, directory, results):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = str(sock.getsockname()[1])
    password = secrets.token_hex(18)
    auth = base64.b64encode(f"admin:{password}".encode()).decode()
    url = f"http://127.0.0.1:{port}/_api"

    def post(path, **body):
        req = urllib.request.Request(url + "/database" + path, json.dumps(body).encode(),
                                     {"Authorization": "Basic " + auth, "Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=30) as response:
            return json.load(response)

    def sql(query, **binds):
        return post("/bench/cursor", query=query, bindVars=binds, cache=False)

    times = {}

    def measure(name, query, **binds):
        samples = []
        for _ in range(10):
            data = sql(query, **binds)
            if data.get("cached") or data["result"] != results.setdefault(name, data["result"]):
                raise ValueError(f"{name}: cached or inconsistent result")
            samples.append(data["executionTimeMs"])
        times[name] = statistics.median(samples[1:])

    server = subprocess.Popen(
        [binary, "--host", "127.0.0.1", "--port", port, "--data-dir", directory],
        env=dict(os.environ, SOLIDB_ADMIN_PASSWORD=password), stdout=subprocess.DEVNULL)
    try:
        for _ in range(100):
            if server.poll() is not None:
                raise RuntimeError("Server exited during startup")
            try:
                with urllib.request.urlopen(url + "/health", timeout=1):
                    break
            except OSError:
                time.sleep(0.1)
        else:
            raise TimeoutError("Server did not start")
        post("", name="bench")
        post("/bench/collection", name="events")
        for start in range(0, 30000, 10000):
            sql("FOR i IN 1..10000 INSERT {x:i+@start,g:i%50,score:(i*971+@start)%30001} INTO events",
                start=start)
        if sql("FOR e IN events COLLECT WITH COUNT INTO n RETURN n")["result"] != [30000]:
            raise ValueError("Incomplete fixture")
        for n in [8, 64, 512, 2048]:
            keys = random.Random(23).sample(range(1, 60001), n)
            measure(f"IN {n}", "FOR e IN events FILTER e.x IN @keys COLLECT WITH COUNT INTO n RETURN n", keys=keys)
        measure("group top 10", "FOR e IN events COLLECT g=e.g AGGREGATE r=ARRAY_AGG(e.score ORDER BY e.score DESC LIMIT 10) SORT g RETURN [g,r]")
        measure("group ranks", "FOR e IN events COLLECT AGGREGATE r=PERCENTILES(e.score,[50,90,99]) RETURN r")
        post("/bench/index/events", name="by_x", type="persistent", fields=["x"])
        for expr in ["e.x IN @keys", "CONTAINS_ARRAY(@keys,e.x)", "POSITION(@keys,e.x)"]:
            measure("indexed " + expr, f"FOR e IN events FILTER {expr} COLLECT WITH COUNT INTO n RETURN n",
                    keys=random.Random(23).sample(range(1, 60001), 512))
        values = random.Random(72).sample(range(150000), 50000)
        measure("array ranks", "RETURN PERCENTILES(@a,[50,90,99])", a=values)
        measure("top 10 numbers", "RETURN TOP_K(@a,10)", a=values)
        measure("top 10 objects", 'RETURN TOP_K(@a,10,"n")', a=[dict(n=i, p="z"*512) for i in values[:5000]])
        return times
    finally:
        server.terminate()
        server.wait(timeout=30)


if __name__ == "__main__":
    before, after = sys.argv[1:]
    results = {}
    runs = [[], []]
    for order in [(0, 1), (1, 0), (0, 1), (1, 0)]:
        for index in order:
            with tempfile.TemporaryDirectory() as tmp:
                runs[index].append(suite((before, after)[index], tmp, results))
    print("case, before_ms, after_ms, speedup")
    for case in runs[0][0]:
        a, b = [statistics.median(r[case] for r in series) for series in runs]
        print(f"{case:36} {a:9.3f} {b:9.3f} {a/b:7.2f}x")
