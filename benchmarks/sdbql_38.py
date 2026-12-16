"""Compare local SoliDB binaries or equivalent list queries.

python3 benchmarks/sdbql_38.py [--lambdas | --strings | --functions | --projection] BEFORE AFTER
python3 benchmarks/sdbql_38.py --lists BINARY
python3 benchmarks/sdbql_38.py --membership BINARY
python3 benchmarks/sdbql_38.py --scale BINARY
python3 benchmarks/sdbql_38.py --latest BINARY
python3 benchmarks/sdbql_38.py --pages BINARY
python3 benchmarks/sdbql_38.py --levenshtein BINARY
"""
import base64
import csv
import json
import os
import random
import secrets
import socket
import statistics
import string
import subprocess
import sys
import tempfile
import time
import urllib.request


def membership(sql, post):
    """Short scope arrays against a constant permission list, median and p95 in ms."""
    post("/bench/collection", name="actions")
    sql('FOR i IN 1..256 INSERT {scopes:["missing",i%2==0?"xl20-P042260":"absent"]} INTO actions')
    allowed = [f"xl20-P{i:06}" for i in range(1, 42261)]
    tests = ["d.scopes ANY IN @allowed", "d.scopes ANY IN @policy.allowed",
             "CONTAINS_ANY(d.scopes,@allowed)", "CONTAINS_ANY(@allowed,d.scopes)",
             "d.scopes ANY IN ids"]
    times = {q: [] for q in tests}
    for run in range(22):
        offset = run % len(tests)
        for q in tests[offset:] + tests[:offset]:
            prefix = "LET ids = @allowed " if q.endswith(" ids") else ""
            args = {"policy": {"allowed": allowed}} if "@policy" in q else {"allowed": allowed}
            data = sql(f"{prefix}FOR d IN actions FILTER {q} COLLECT WITH COUNT INTO n RETURN n", **args)
            if data.get("cached") or data["result"] != [128]:
                raise ValueError(f"{q}: incorrect or cached result")
            if run:
                times[q].append(data["executionTimeMs"])
    for q, samples in times.items():
        print(q, statistics.median(samples), sorted(samples)[19])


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


def latest(sql, post):
    post("/bench/collection", name="readings")
    for start in range(0, 100000, 10000):
        sql("FOR n IN 1..10000 LET k=n+@start "
            "INSERT {tenant:'a',device:k%1000,at:k} INTO readings", start=start)
    query = ("FOR d IN readings FILTER d.tenant=='a' "
             "LATEST BY d.device ORDER BY d.at DESC SORT d.device RETURN d.at")
    for indexed in (False, True):
        if indexed:
            post("/bench/index/readings", name="latest", type="persistent",
                 fields=["tenant", "device", "at"])
        samples = []
        for _ in range(6):
            data = sql(query)
            if data.get("cached") or data["result"] != [100000, *range(99001, 100000)]:
                raise ValueError("Unexpected LATEST BY winners")
            samples.append(data["executionTimeMs"])
        print("latest", "index" if indexed else "scan", statistics.median(samples[1:]), "ms")


def scale(sql, post, pid):
    """Compare equivalent filters over disjoint 100k-document tenants.

    Report total server time for a sweep and sampled process RSS (including
    storage cache). Candidate counts follow from the deterministic tags.
    """
    import threading
    from pathlib import Path

    post("/bench/collection", name="events")
    post("/bench/index/events", name="by_tenant", type="persistent", fields=["tenant"])
    post("/bench/index/events", name="by_tags", type="multikey", fields=["tenant", "tags"])
    queries = [
        "FOR d IN events OPTIONS {indexHint:'by_tenant',forceIndexHint:true} "
        "FILTER d.tenant==@t AND IS_ARRAY(d.tags) AND LENGTH(INTERSECTION(d.tags,@tags))>0 SORT d.i RETURN d.i",
        "FOR d IN events OPTIONS {indexHint:'by_tags',forceIndexHint:true} "
        "FILTER d.tenant==@t AND IS_ARRAY(d.tags) AND CONTAINS_ANY(d.tags,@tags) SORT d.i RETURN d.i",
    ]
    completed = 0
    for tenants in (1, 10, 100):
        for tenant in range(completed, tenants):
            for start in range(0, 100000, 10000):
                sql("FOR n IN 1..10000 LET k=n+@start "
                    "INSERT {tenant:@t,i:k,tags:[k%10000,(k+1)%10000]} INTO events",
                    start=start, t=tenant)
        completed = tenants
        print("loaded", tenants * 100000, flush=True)
        for query in queries:
            samples = []
            rss = []
            stop = threading.Event()

            def watch():
                while not stop.is_set():
                    rss.append(int(Path(f"/proc/{pid}/statm").read_text().split()[1]))
                    stop.wait(0.02)

            thread = threading.Thread(target=watch)
            thread.start()
            try:
                for repeat in range(4):
                    elapsed = 0
                    for t in range(tenants):
                        data = sql(query, t=t, tags=[15, 16])
                        expected = [n + j for n in range(0, 100000, 10000) for j in (14, 15, 16)]
                        if data.get("cached") or data["result"] != expected:
                            raise ValueError(f"mismatch for tenant {t}")
                        elapsed += data["executionTimeMs"]
                    if repeat:
                        samples.append(elapsed)
            finally:
                stop.set()
                thread.join()
            candidates = 30 if "by_tags" in query else 100000
            print("documents", tenants * 100000, "candidates", candidates * tenants,
                  "median_ms", round(statistics.median(samples), 3),
                  "peak_rss_MiB", round(max(rss) * os.sysconf("SC_PAGE_SIZE") / 2**20, 1),
                  flush=True)


def pages(sql, post):
    """Page totals, deep offsets and skewed posting lists, with exact checks."""
    post("/bench/collection", name="ev")
    for start in range(0, 50000, 10000):
        sql("FOR n IN 1..10000 LET k=n+@base "
            "INSERT {v:k,g:'a',t:[1,2,3,k%1000],pad:@pad} INTO ev", base=start, pad="z"*400)
    post("/bench/index/ev", name="byv", type="persistent", fields=["v"], sparse=False)
    post("/bench/index/ev", name="tags", type="multikey", fields=["g", "t"])

    def check(label, query, expected, unordered=False):
        samples = []
        for _ in range(5):
            data = sql(query)
            result = sorted(data["result"]) if unordered else data["result"]
            if data.get("cached") or result != expected:
                raise ValueError(f"{label}: cached or incorrect result")
            samples.append(data["executionTimeMs"])
        print(label, statistics.median(samples[1:]), "ms", flush=True)

    check("total", "FOR d IN ev SORT d.v LIMIT 20 RETURN [d.v,FULL_COUNT()]",
          [[i, 50000] for i in range(1, 21)])
    check("offset", "FOR d IN ev SORT d.v LIMIT 49000,20 RETURN d.v", list(range(49001, 49021)))
    check("cursor", "FOR d IN ev FILTER d.v>49000 SORT d.v LIMIT 20 RETURN d.v", list(range(49001, 49021)))
    for tags in ("[777]", "[777,1]", "[1,2,3,777]"):
        check(tags, "FOR d IN ev OPTIONS {indexHint:'tags',forceIndexHint:true} "
              f"FILTER d.g=='a' AND IS_ARRAY(d.t) AND CONTAINS_ALL(d.t,{tags}) RETURN d.v",
              list(range(777, 50000, 1000)), unordered=True)


def levenshtein(sql, post, measure):
    """Fixed lengths rule out the cheap length-difference rejection."""
    rng = random.Random(44)
    cases = [(8, 100000), (16, 100000), (32, 100000), (64, 10000), (128, 10000)]
    for n, rows in cases + [(32, 10000)]:
        near = (n, rows) == (32, 10000)
        name = f"words{n}" if not near else "near"
        post("/bench/collection", name=name)
        target = ("ébcdefgh" if near else "abcdefgh") * (n // 8)
        for _ in range(rows // 5000):
            if near:
                # Two substitutions at opposite ends defeat affix trimming.
                docs = [{"s": "x" + target[1:-1] + "🍐"} for _ in range(5000)]
            else:
                docs = [{"s": "".join(rng.choices(string.ascii_lowercase, k=n))}
                        for _ in range(5000)]
                docs[0]["s"] = target[:-1] + "z"
            data = sql(f"FOR item IN @docs INSERT item INTO {name}", docs=docs)
            if data["inserted"] != len(docs):
                raise ValueError("Incomplete word collection")
        for predicate in ("LEVENSHTEIN(w.s,@q) <= 2", "LEVENSHTEIN_MATCH(w.s,@q,2)"):
            query = f"FOR w IN {name} FILTER {predicate} COLLECT WITH COUNT INTO cnt RETURN cnt"
            result, elapsed = measure(f"{name} {predicate}", query, q=target)
            if result != [rows if near else rows // 5000]:
                raise ValueError("Unexpected edit-distance matches")
            print(f"{name:9} {rows:6} rows, {predicate:30} {elapsed:9.3f} ms", flush=True)


def strings(sql, post, measure):
    rng = random.Random(44)
    expressions = ["w.s", "LIKE(w.s,'A%')", "FIND_FIRST(w.s,'a')", "FIND_LAST(w.s,'a')",
                   "ENCODE_URI(w.s)", "CAMEL_CASE(w.s)", "KEBAB_CASE(w.s)", "SNAKE_CASE(w.s)",
                   "JARO_WINKLER(w.s,@q)", "SIMILARITY(w.s,@q)", "NGRAM_MATCH(w.s,@q,0.7,3)",
                   "NGRAM_SIMILARITY(w.s,@q,3)", "NGRAM_POSITIONAL_SIMILARITY(w.s,@q,3)"]
    for size in (32, 128):
        for label, letters in [("ASCII", string.ascii_lowercase), ("Unicode", "abcéœûßδ水🤔áëşá")]:
            collection = f"{label}{size}"
            post("/bench/collection", name=collection)

            def word():
                return "".join("A" + "".join(rng.choices(letters, k=6)) + " " for _ in range(size // 8))

            docs = [{"s": word(), "n": i + 10} for i in range(1000)]
            target = word()
            if sql(f"FOR item IN @docs INSERT item INTO {collection}", docs=docs)["inserted"] != len(docs):
                raise ValueError("Incomplete string fixture")
            for expr in expressions:
                binds = {"q": target} if "@q" in expr else {}
                sql(f"FOR w IN {collection} LIMIT 1 RETURN {expr}", **binds)
                query = f"FOR w IN {collection} FILTER {expr} != null COLLECT WITH COUNT INTO cnt RETURN cnt"
                result, _ = measure(f"{collection} {expr.split('(')[0]}", query, **binds)
                if result != [len(docs)]:
                    raise ValueError(f"{expr} skipped rows")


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
        return results[name], times[name]

    server = subprocess.Popen(
        [binary, "--host", "127.0.0.1", "--port", port, "--data-dir", directory],
        env=dict(os.environ, SOLIDB_ADMIN_PASSWORD=password,
                 SOLIDB_COUNT_FIELDS="counted.tenant" if mode == "--counts" else ""), stdout=subprocess.DEVNULL)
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
        if mode == "--projection":
            from sdbql_functions import projection
            projection(sql, post, measure)
            return times
        if mode == "--functions":
            from sdbql_functions import functions
            functions(sql, post, measure, results)
            return times
        if mode == "--strings":
            strings(sql, post, measure)
            return times
        if mode == "--levenshtein":
            return levenshtein(sql, post, measure)
        if mode == "--counts":
            for name in ("plain", "counted"):
                post("/bench/collection", name=name)
                start = time.monotonic()
                for base in range(0, 100000, 10000):
                    sql(f"FOR n IN 1..10000 LET k=n+@base INSERT {{_key:TO_STRING(k), tenant:k%10==0?'b':'a', v:k}} INTO {name}", base=base)
                insert_ms = (time.monotonic() - start) * 1000
                query = f"FOR d IN {name} FILTER d.tenant == @t COLLECT WITH COUNT INTO n RETURN n"
                measure(name, query, t="a")
                assert results[name] == [90000], results[name]
                sql(f"UPDATE '1' WITH {{tenant:'b'}} IN {name}")
                sql(f"REMOVE '2' IN {name}")
                for t, expected in [("a", 89998), ("b", 10001), ("absent", 0)]:
                    assert sql(query, t=t)["result"] == [expected]
                for action, expected in (("rollback", 89998), ("commit", 89999)):
                    tx = post("/bench/transaction/begin", isolationLevel="serializable")["id"]
                    path = f"/bench/transaction/{tx}"
                    post(path + "/query", query=f"INSERT {{_key:'new',tenant:'a'}} INTO {name}")
                    assert post(path + "/query", query=query, bindVars={"t": "a"})["result"] == [89999]
                    assert sql(query, t="a")["result"] == [89998]
                    post(path + "/" + action)
                    assert sql(query, t="a")["result"] == [expected]
                print(f"{name}: insert {insert_ms:.1f} ms, count {times[name]:.4f} ms")
            return
        if mode == "--pages":
            return pages(sql, post)
        if mode == "--latest":
            return latest(sql, post)
        if mode == "--scale":
            return scale(sql, post, server.pid)
        if mode == "--membership":
            return membership(sql, post)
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
    single = ("--levenshtein", "--counts", "--membership", "--lists", "--scale", "--latest", "--pages")
    mode = sys.argv[1] if sys.argv[1] in (*single, "--lambdas", "--strings", "--functions", "--projection") else None
    if mode in single:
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
    if mode in ("--functions", "--projection"):
        writer = csv.writer(sys.stdout)
        writer.writerow(["case", "before_ms", "after_ms", "speedup", "before1", "before2",
                         "before3", "before4", "after1", "after2", "after3", "after4"])
        for case in runs[0][0]:
            old, new = [[r[case] for r in series] for series in runs]
            a, b = statistics.median(old), statistics.median(new)
            writer.writerow([case, round(a, 6), round(b, 6), round(a / b, 3), *old, *new])
        sys.exit(0)
    print("case, before_ms, after_ms, speedup")
    for case in runs[0][0]:
        a, b = [statistics.median(r[case] for r in series) for series in runs]
        print(f"{case:36} {a:9.3f} {b:9.3f} {a/b:7.2f}x")
