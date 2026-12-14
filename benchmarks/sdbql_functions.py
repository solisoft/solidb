"""Non-string workloads for sdbql_38.py --functions BEFORE AFTER."""
import random

LISTS = [
    "w.a",
    "LENGTH(w.a)",
    "SUM(w.a)",
    "AVG(w.a)",
    "MEDIAN(w.a)",
    "MAD(w.a)",
    "MODE(w.a)",
    "COUNT_DISTINCT(w.a)",
    "VARIANCE(w.a)",
    "STDDEV(w.a)",
    "APPROX_COUNT_DISTINCT(w.a)",
    "SORTED(w.a)",
    "SORTED_UNIQUE(w.a)",
    "UNIQUE(w.a)",
    "VECTOR_NORMALIZE(w.a)",
    "DELTA(w.a)",
    "CUMULATIVE_SUM(w.a)",
    "ZSCORE(w.a)",
    "ANOMALY_SCORE(w.a)",
    "CORR(w.a,w.b)",
    "SUM_PRODUCT(w.a,w.b)",
    "VECTOR_DISTANCE(w.a,w.b)",
    "VECTOR_SIMILARITY(w.a,w.b)",
    "UNION(w.a,w.b)",
    "INTERSECTION(w.a,w.b)",
    "UNION_COUNT(w.a,w.b)",
    "INTERSECTION_COUNT(w.a,w.b)",
    "CONTAINS_ANY(w.a,w.b)",
    "MINUS(w.a,w.b)",
    "REMOVE_VALUES(w.a,w.b)",
    "OUTERSECTION(w.a,w.b)",
    "PERCENTILE(w.a,95)",
    "PERCENTILES(w.a,[25,50,95])",
    "HISTOGRAM(w.a,10)",
    "TOP_K(w.a,10)",
    "MOVING_AVG(w.a,32)",
    "MOVING_MEDIAN(w.a,32)",
    "MOVING_PERCENTILE(w.a,32,95)",
    "EMA(w.a,0.2)",
    "MAP(w.a,x -> x+1)",
    "FILTER(w.a,x -> x>10)",
    "SORT_BY(w.a,x -> x)",
    "COUNT_BY(w.a,x -> x%10)",
    "GROUP_BY(w.a,x -> x%10)",
    "MAP(w.a,x -> x)",
    "POSITION(w.a,-1)",
    "FIRST(w.a)",
    "LAST(w.a)",
]

OBJECTS = [
    "w.o",
    "w.o.k0",
    "GET(w.o,'k0')",
    "HAS(w.o,'k0')",
    "KEEP(w.o,'k0')",
    "UNSET(w.o,'k0')",
    "SET_PATH(w.o,'k0',7)",
    "KEYS(w.o)",
    "VALUES(w.o)",
    "ENTRIES(w.o)",
    "JSON_STRINGIFY(w.o)",
    "MERGE(w.o,{k0:7})",
    "DEEP_MERGE(w.o,{k0:7})",
    "JSON_SCHEMA_VALID(w.o,{type:'object',required:['k0']})",
]

SCALAR = [
    "w.lat",
    "SQRT(w.lat)",
    "ROUND(w.lat,2)",
    "DATE_YEAR(w.d)",
    "DATE_TIMESTAMP(w.d)",
    "DATE_FORMAT(w.d,'%d/%m/%Y %H:%M')",
    "DATE_DIFF(w.d,'2026-01-01','day')",
    "DATE_ADD(w.d,10,'day')",
    "DATE_BUSINESS_DAYS(w.d,'2026-01-01')",
    "DATE_ADD_BUSINESS_DAYS(w.d,250)",
    "DATE_ADD_BUSINESS_DAYS(w.d,5)",
    "DISTANCE(w.lat,2,45,4)",
    "GEO_DISTANCE({lat:w.lat,lon:2},{lat:45,lon:4})",
    "JSON_PARSE(w.s)",
    "JSON_SCHEMA_VALID(w.o,{type:'object',required:['k0']})",
    "JSON_SCHEMA_ERRORS(w.o,{type:'object',required:['k0']})",
    "SHA256(w.s)",
    "MD5(w.s)",
]


def functions(sql, post, measure, results):
    def run(group, size, docs, expressions):
        collection = f"{group}{size}"
        post("/bench/collection", name=collection)
        for i, doc in enumerate(docs):
            doc["_key"] = f"k{i}"
        if sql(f"FOR item IN @docs INSERT item INTO {collection}", docs=docs)["inserted"] != len(docs):
            raise ValueError(f"Incomplete fixture for {collection}")
        for expr in expressions:
            label = f"{collection} {expr}"
            # Check a deterministic sample outside the timed scan.
            sample = sql(f"FOR w IN {collection} FILTER w._key == 'k0' RETURN {expr}")["result"]
            if len(sample) != 1 or sample[0] is None or sample != results.setdefault(("sample", label), sample):
                raise ValueError(f"Inconsistent sample for {label}")
            query = f"FOR w IN {collection} FILTER {expr} != null COLLECT WITH COUNT INTO cnt RETURN cnt"
            values, _ = measure(label, query)
            if values != [len(docs)]:
                raise ValueError(f"{label} skipped rows")

    rng = random.Random(44)
    for n in (32, 256, 1024):
        nums = range(1, n + 1)
        run("lists", n, [{"a": rng.choices(nums, k=n), "b": rng.choices(nums, k=n)}
                         for _ in range(100)], LISTS)
        run("objects", n, [{"o": {f"k{j}": j + i for j in range(n)}} for i in range(100)], OBJECTS)
    run("scalar", 1, [{"d": f"2025-01-{i % 28 + 1:02}T10:12:00Z", "lat": 44 + i / 1000,
                       "o": {"k0": i}, "s": '{"k0":' + str(i) + '}'} for i in range(1000)], SCALAR)

    post("/bench/collection", name="tiny")
    sql('FOR i IN 1..1000 INSERT {k:CONCAT("k",TO_STRING(i%32)),i:i,d:"2025-01-01"} INTO tiny')
    rng = random.Random(44)
    for n in (32, 1024):
        array = rng.choices(range(1, n + 1), k=n)
        obj = {f"k{i}": i for i in range(n)}
        members = set(array)
        expected = [i in members for i in range(1, 1001)]
        for expr in ("GET(@o,w.k)", "@o[w.k]", "HAS(@o,w.k)", "CONTAINS_ANY(@a,[w.i])",
                     "CONTAINS_ALL(@a,[w.i])", "INTERSECTION_COUNT(@a,[w.i])",
                     "POSITION(@a,w.i)", "w.i IN @a"):
            binds = {"a": array} if "@a" in expr else {"o": obj}
            query = f"FOR w IN tiny SORT w.i RETURN {expr}"
            values, _ = measure(f"shared{n} {expr}", query, **binds)
            if "@a" in expr:
                reference = expected
            elif expr.startswith("HAS"):
                reference = [True] * 1000
            else:
                reference = [i % 32 for i in range(1, 1001)]
            if values != reference:
                raise ValueError(f"Incorrect results for {expr}")
    measure("scalar1 DATE_ADD_BUSINESS_DAYS(w.d,2500)",
            "FOR w IN tiny FILTER DATE_ADD_BUSINESS_DAYS(w.d,2500) != null "
            "COLLECT WITH COUNT INTO cnt RETURN cnt")


def projection(sql, post, measure):
    """Compare scans of nested objects with a direct field and a dynamic key."""
    for size in (32, 256, 1024):
        collection = f"objects{size}"
        post("/bench/collection", name=collection)
        docs = [{"_key": f"k{i:03}", "key": "k0",
                 "suffix": "missing" if i % 10 == 0 else str((i * 73) % size),
                 "selector": "absent" if i % 10 == 0 else f"k{(i * 73) % size}",
                 "o": {f"k{j}": i + j for j in range(size)}}
                for i in range(100)]
        if sql(f"FOR item IN @docs INSERT item INTO {collection}", docs=docs)["inserted"] != len(docs):
            raise ValueError(f"Incomplete fixture for {collection}")
        numbers = list(range(len(docs)))
        pairs = [{k: d["o"][k] for k in (d["key"], d["selector"]) if k in d["o"]} for d in docs]
        for expr, expected in [
            ("KEEP(w.o,w.key,w.selector)", pairs),
            ("KEEP(w.o,[w.key,w.selector])", pairs),
            ("[GET(w.o,w.key),GET(w.o,w.selector,-1)]",
             [[d["o"][d["key"]], d["o"].get(d["selector"], -1)] for d in docs]),
            ("[HAS(w.o,w.selector),GET(w.o,w.key)]",
             [[d["selector"] in d["o"], d["o"][d["key"]]] for d in docs]),
            ("KEEP(w.o,w.key,CONCAT('k',w.suffix))", pairs),
            ("w.o.k0", numbers),
            ("GET(w.o,'k0')", numbers),
            (f"GET(w.o,'k{size - 1}')", [i + size - 1 for i in numbers]),
            ("GET(w.o,'absent',-1)", [-1] * len(docs)),
            ("KEEP(w.o,'k0','k1')", [{"k0": i, "k1": i + 1} for i in numbers]),
            ("GET(w,'o.k0')", numbers),
            ("HAS(w.o,'k0')", [True] * len(docs)),
            ("KEEP(w.o,'k0')", [{"k0": i} for i in numbers]),
            ("GET(w.o,w.key)", numbers),
            ("GET(w.o,w.selector,-1)", [d["o"].get(d["selector"], -1) for d in docs]),
            ("HAS(w.o,w.selector)", [d["selector"] in d["o"] for d in docs]),
            ("KEEP(w.o,w.selector)", [{k: v for k, v in d["o"].items() if k == d["selector"]}
                                      for d in docs]),
            ("GET(w.o,CONCAT('k',w.suffix),-1)", [d["o"].get("k" + d["suffix"], -1) for d in docs]),
            ("HAS(w.o,CONCAT('k',w.suffix))", ["k" + d["suffix"] in d["o"] for d in docs]),
            ("KEEP(w.o,CONCAT('k',w.suffix))", [{k: v for k, v in d["o"].items() if k == "k" + d["suffix"]}
                                                for d in docs]),
            ("GET(w.o,CONCAT(w.selector,''),-1)", [d["o"].get(d["selector"], -1) for d in docs]),
        ]:
            scan = f"FOR w IN {collection}"
            rows, _ = measure(f"{collection} RETURN {expr}", f"{scan} SORT w._key RETURN {expr}")
            if rows != expected:
                raise ValueError(f"Incorrect projected rows for {expr}")
            count, _ = measure(f"{collection} COUNT {expr}",
                               f"{scan} FILTER {expr} != null COLLECT WITH COUNT INTO cnt RETURN cnt")
            if count != [len(docs)]:
                raise ValueError(f"Incorrect count for {expr}")
