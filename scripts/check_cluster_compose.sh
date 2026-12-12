#!/usr/bin/env bash
# Validate argv after Compose interpolation without starting any containers.
set -euo pipefail
cd "$(dirname "$0")/.."
export SOLIDB_ADMIN_PASSWORD=placeholder JWT_SECRET=placeholder SOLIDB_METRICS_TOKEN=placeholder
docker compose -f docker-compose.yml config -q
docker compose -f docker-compose-cluster.yml config --format json | python3 -c '
import json, sys
nodes = json.load(sys.stdin)["services"]
assert len(nodes) == 3
for name, service in nodes.items():
    argv = service["command"]
    assert argv[0] == "solidb", name
    assert argv[argv.index("--node-id")+1] == name
    assert argv[argv.index("--advertise")+1] == name + ":6745"
    peers = [argv[i+1] for i, flag in enumerate(argv) if flag == "--peer"]
    assert sorted(peers) == sorted(n + ":6745" for n in nodes if n != name)
'
