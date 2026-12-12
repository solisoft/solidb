#!/bin/bash
# Fast parallel insertion test for sharding disk usage

set -e
export JWT_SECRET="test-secret-for-sharding-verification-12345"
export SOLIDB_ADMIN_PASSWORD="admin"

# Cleanup
run_dir=$(mktemp -d)
echo "Run directory: $run_dir"
cleanup_nodes() {
    local pid
    for pid in $(jobs -pr); do
        kill "$pid" 2>/dev/null || true
    done
    wait || true
}
requests=()
wait_requests() {
    local pid
    for pid in "${requests[@]}"; do wait "$pid"; done
    requests=()
}
trap cleanup_nodes EXIT
trap 'exit 130' INT TERM
openssl rand -hex 32 > "$run_dir/key"
sleep 1

mkdir -p "$run_dir"/n1 "$run_dir"/n2 "$run_dir"/n3

echo "Compiling..."
cargo build --quiet 2>/dev/null

BIN=./target/debug/solidb

# Start 3-node cluster
echo "Starting 3-node cluster..."
$BIN --keyfile "$run_dir/key" --port 8001 --replication-port 9001 --data-dir "$run_dir"/n1 > "$run_dir"/n1.log 2>&1 &
PID1=$!
sleep 2
$BIN --keyfile "$run_dir/key" --port 8002 --replication-port 9002 --peer 127.0.0.1:9001 --data-dir "$run_dir"/n2 > "$run_dir"/n2.log 2>&1 &
PID2=$!
sleep 2
$BIN --keyfile "$run_dir/key" --port 8003 --replication-port 9003 --peer 127.0.0.1:9001 --data-dir "$run_dir"/n3 > "$run_dir"/n3.log 2>&1 &
PID3=$!
sleep 10

echo "Cluster PIDs: $PID1 $PID2 $PID3"

# Create collections
curl -s -u admin:admin -X POST http://localhost:8001/_api/database/_system/collection \
  -H "Content-Type: application/json" -d '{"name": "users"}' > /dev/null
curl -s -u admin:admin -X POST http://localhost:8001/_api/database/_system/collection \
  -H "Content-Type: application/json" -d '{"name": "users2", "numShards": 3, "replicationFactor": 2}' > /dev/null

sleep 2

# Generate payload (100 bytes - shorter for cmdline)
PAYLOAD=$(printf 'x%.0s' {1..100})

# Insert 100 docs using parallel background jobs
echo "Inserting 100 documents into 'users' (unsharded)..."
for i in $(seq 1 100); do
  curl -s -u admin:admin -X POST \
    "http://localhost:8001/_api/database/_system/document/users" \
    -H "Content-Type: application/json" \
    -d "{\"_key\": \"doc$i\", \"value\": \"$PAYLOAD\"}" > /dev/null &
  requests+=("$!")
  # Limit parallelism
  if (( i % 20 == 0 )); then wait_requests; fi
done
wait_requests

echo "Inserting 100 documents into 'users2' (sharded RF=2)..."
for i in $(seq 1 100); do
  curl -s -u admin:admin -X POST \
    "http://localhost:8001/_api/database/_system/document/users2" \
    -H "Content-Type: application/json" \
    -d "{\"_key\": \"doc$i\", \"value\": \"$PAYLOAD\"}" > /dev/null &
  requests+=("$!")
  if (( i % 20 == 0 )); then wait_requests; fi
done
wait_requests

sleep 10  # Wait for replication

echo ""
echo "============================================="
echo "DISK USAGE PER NODE"
echo "============================================="
echo ""
echo "Node 1 (coordinator):"
du -sh "$run_dir"/n1
echo ""
echo "Node 2:"
du -sh "$run_dir"/n2
echo ""
echo "Node 3:"
du -sh "$run_dir"/n3

# Cleanup


echo ""
echo "============================================="
echo "EXPECTED BEHAVIOR:"
echo "============================================="
echo "With 100 docs each, ~500 bytes payload each:"
echo ""
echo "users (unsharded, replicated to ALL nodes):"
echo "  - 100 docs on EACH node = 100 copies total on each node"
echo "  - Per-node data: ~50KB + overhead"
echo ""
echo "users2 (sharded 3 shards, RF=2):"
echo "  - Each doc on 2 of 3 nodes = ~66 docs per node"
echo "  - Per-node data: ~33KB + overhead"
echo ""
echo "CONCLUSION: If sharding works correctly,"
echo "users2 should use LESS space per node than users"
