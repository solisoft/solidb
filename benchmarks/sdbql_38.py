"""Compare local SoliDB binaries or equivalent list queries.

python3 benchmarks/sdbql_38.py [--lambdas] BEFORE AFTER
python3 benchmarks/sdbql_38.py --lists BINARY
"""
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


def lists(sql, post):
    for name in ["indicators", "links"]:
        post("/bench/collection", name=name)
    for offset in range(0, 81000, 9000):
        prefix = "FOR i IN 1..9000 LET k=i+@offset "
        sql(prefix + 'INSERT {customer_id:"a",id:k,metric_ids:[k%1000,(k+37)%1000]} INTO indicators',
            offset=offset)
        sql(prefix + 'FOR m IN [k%1000,(k+37)%1000] INSERT {customer_id:"a",id:k,metric_id:m} INTO links',
            offset=offset)
    for name, fields in [("indicators", ["customer_id"]), ("links", ["customer_id", "metric_id"])]:
        post("/bench/index/" + name, name="by_metric", type="persistent", fields=fields)

    def compare(label, queries, check, **binds):
        times = [[] for _ in queries]
        reference = None
        for r in range(8):
            for j in range(len(queries)):
                index = (j + r) % len(queries)
                data = sql(queries[index], **binds)
                if reference is None:
                    reference = data["result"]
                if data.get("cached") or not check(reference) or reference != data["result"]:
                    raise ValueError(f"{label}: incorrect or cached result")
                if r:
                    times[index].append(data["executionTimeMs"])
        print(label, [round(statistics.median(t), 3) for t in times], "ms")

    compare("array / indexed links", [
        "FOR d IN indicators FILTER d.customer_id == @customer AND @metric IN d.metric_ids SORT d.id RETURN d.id",
        "FOR d IN links FILTER d.customer_id == @customer AND d.metric_id == @metric SORT d.id RETURN d.id",
    ], lambda rows: len(rows) == 162, customer="a", metric=12)
    base = "FOR d IN indicators FILTER d.customer_id == @customer AND d.id % 3 != 0 "
    ordered = base + "SORT d.id % 77 ASC, d.id ASC "
    compare("sort / separate count / bounded aggregate", [
        f"LET rows = ({ordered}RETURN d.id) RETURN [LENGTH(rows),SLICE(rows,0,50)]",
        f"LET total = FIRST(({base}COLLECT WITH COUNT INTO n RETURN n)) "
        f"LET rows = ({ordered}LIMIT 50 RETURN d.id) RETURN [total,rows]",
        base + "COLLECT AGGREGATE n=COUNT(), rows=ARRAY_AGG(d.id ORDER BY d.id % 77 ASC, d.id ASC LIMIT 50) RETURN [n,rows]",
    ], lambda rows: rows[0][0] == 54000 and len(rows[0][1]) == 50, customer="a")


    post("/bench/collection", name="answers")
    for offset in range(0, 100000, 10000):
        sql('FOR i IN 0..9999 LET k=i+@offset INSERT {customer_id:"a",perimeter_id:k%250,'
            'requirement_id:FLOOR(k/250)%20,campaign_id:FLOOR(k/5000),score:k%99} INTO answers',
            offset=offset)
    post("/bench/index/answers", name="by_perimeter", type="persistent",
         fields=["customer_id", "perimeter_id"])
    prefix = ("FOR a IN answers FILTER a.customer_id == @customer AND a.perimeter_id IN @perimeters "
              "LET moment = @moments[a.campaign_id] FILTER moment != null ")
    compare("QUALIFY / ARG_MAX", [
        prefix + "QUALIFY ROW_NUMBER() OVER (PARTITION BY a.perimeter_id,a.requirement_id "
        "ORDER BY moment DESC) == 1 SORT a.perimeter_id,a.requirement_id RETURN [a.perimeter_id,a.requirement_id,a.score]",
        prefix + "COLLECT p=a.perimeter_id,r=a.requirement_id AGGREGATE s=ARG_MAX(a.score,moment) "
        "SORT p,r RETURN [p,r,s]",
    ], lambda rows: len(rows) == 5000, customer="a", perimeters=list(range(250)), moments=list(range(20)))


def suite(binary, directory, results, mode):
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
        data = post("/bench/cursor", query=query, bindVars=binds, cache=False, batchSize=10000)
        if data.get("has_more") or data.get("hasMore"):
            raise ValueError("Unexpected partial cursor")
        return data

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
        if mode == "--lists":
            return lists(sql, post)
        if mode == "--lambdas":
            values = random.Random(72).sample(range(150000), 50000)
            measure("MAP arithmetic", "RETURN SUM(MAP(@a, x -> x * 2))", a=values)
            measure("FILTER threshold", "RETURN LENGTH(FILTER(@a, x -> x > 75000))", a=values)
            measure("FILTER_MAP", "RETURN SUM(FILTER_MAP(@a, x -> x > 75000, x -> x * 2))", a=values)
            measure("MAP captured", "RETURN SUM(MAP(@a, x -> x * @scale))", a=values, scale=2)
            measure("SUM_BY field", "RETURN SUM_BY(@a, x -> x.n)", a=[{"n": x} for x in values[:10000]])
            return times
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
    mode = sys.argv[1] if sys.argv[1:2] in (["--lists"], ["--lambdas"]) else None
    if mode == "--lists":
        with tempfile.TemporaryDirectory() as tmp:
            suite(sys.argv[2], tmp, {}, mode)
        sys.exit(0)
    before, after = sys.argv[2 if mode else 1:]
    results = {}
    runs = [[], []]
    for order in [(0, 1), (1, 0), (0, 1), (1, 0)]:
        for index in order:
            with tempfile.TemporaryDirectory() as tmp:
                runs[index].append(suite((before, after)[index], tmp, results, mode))
    print("case, before_ms, after_ms, speedup")
    for case in runs[0][0]:
        a, b = [statistics.median(r[case] for r in series) for series in runs]
        print(f"{case:36} {a:9.3f} {b:9.3f} {a/b:7.2f}x")
