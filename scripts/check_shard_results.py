"""Compare a standalone collection and a sharded one against an in-memory model."""

import argparse
import base64
import json
import os
import random
import secrets
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.request import Request, urlopen


def check(post, seed):
    rng = random.Random(seed)
    shards = seed % 4 + 2
    names = ("plain", "split")

    def query(statement, expected):
        rows = post("/cursor", {"query": statement, "cache": False})["result"]
        if rows != expected:
            raise AssertionError((seed, statement, expected, rows))

    for name in names:
        options = {"numShards": shards} if name == "split" else {}
        post("/collection", {"name": name, **options})
        post("/vector/" + name, {
            "name": "vec", "field": "emb", "dimension": 2, "metric": "euclidean",
        })

    ids = list(range(32))
    rng.shuffle(ids)
    for n in ids:
        for name in names:
            post("/document/" + name, {
                "_key": str(n), "emb": [n, 1], "even": n % 2 == 0, "score": n,
            })

    # Non-integral coordinates avoid ties at the cutoff.
    for k in (1, 3, 7, 10):
        for x in (3.2, 12.1, 29.3):
            for even in (True, False, None):
                eligible = [n for n in ids if even is None or (n % 2 == 0) == even]
                nearest = sorted(eligible, key=lambda n: abs(n - x))[:k]
                options = "" if even is None else "," + json.dumps({"filter": {"even": even}})
                for name in names:
                    query(
                        f'FOR r IN VECTOR_SEARCH("{name}","vec",[{x},1],{k}{options}) '
                        'RETURN r.doc._key',
                        [str(n) for n in nearest],
                    )

    scores = {str(n): n for n in ids}
    for i in range(60):
        key = str(rng.choice(ids))
        score = rng.randrange(100)
        if key not in scores:
            stmt = f'INSERT {{_key:"{key}",score:{score}}} INTO @target RETURN NEW.score'
            scores[key] = score
        elif i % 4 == 0:
            stmt = f'REMOVE "{key}" IN @target RETURN OLD.score'
            score = scores.pop(key)
        else:
            stmt = f'UPDATE "{key}" WITH {{score:{score}}} IN @target RETURN NEW.score'
            scores[key] = score
        for name in names:
            query(stmt.replace("@target", name), [score])
            if i % 10 == 9:
                query(f"FOR d IN {name} SORT d._key RETURN [d._key,d.score]",
                      [[k, scores[k]] for k in sorted(scores)])
    print(f"Seed {seed}, {shards} shards. 72 vector checks, 120 mutations, 12 scans passed.")


def run(binary, seed):
    password = secrets.token_hex(24)
    token = base64.b64encode(f"admin:{password}".encode()).decode()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    root = f"http://127.0.0.1:{port}/_api"

    def post(path, body):
        req = Request(root + "/database/_system" + path, json.dumps(body).encode(),
                      {"Authorization": f"Basic {token}", "Content-Type": "application/json"})
        with urlopen(req, timeout=10) as response:
            return json.load(response)

    with tempfile.TemporaryDirectory() as data:
        server = subprocess.Popen(
            [binary, "--host", "127.0.0.1", "--port", str(port), "--data-dir", data],
            env={**os.environ, "SOLIDB_ADMIN_PASSWORD": password, "RUST_LOG": "error"},
            stdout=subprocess.DEVNULL,
        )
        try:
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError("Temporary server exited")
                try:
                    with urlopen(root + "/health", timeout=1):
                        break
                except OSError:
                    time.sleep(0.1)
            else:
                raise TimeoutError("Temporary server did not start")
            check(post, seed)
        finally:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/ci/solidb"))
    parser.add_argument("--seed", type=int, default=22)
    args = parser.parse_args()
    run(args.binary, args.seed)
