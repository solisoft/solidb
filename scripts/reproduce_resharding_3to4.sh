#!/bin/bash
# Reproduce the 3-to-4 shard resharding issue

set -e
cd "$(dirname "$0")/.."

BIN="./target/debug/solidb"
export SOLIDB_ADMIN_PASSWORD="admin"
export JWT_SECRET="test-secret-for-resharding-12345"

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

mkdir -p "$run_dir"/node{1,2,3,4}

echo "Compiling..."
cargo build --quiet 2>/dev/null

echo "Starting 4-node cluster..."
$BIN --keyfile "$run_dir/key" --port 8001 --replication-port 9001 --data-dir "$run_dir"/node1 > "$run_dir"/node1.log 2>&1 &
PID1=$!
sleep 2
$BIN --keyfile "$run_dir/key" --port 8002 --replication-port 9002 --peer 127.0.0.1:9001 --data-dir "$run_dir"/node2 > "$run_dir"/node2.log 2>&1 &
PID2=$!
sleep 2
$BIN --keyfile "$run_dir/key" --port 8003 --replication-port 9003 --peer 127.0.0.1:9001 --data-dir "$run_dir"/node3 > "$run_dir"/node3.log 2>&1 &
PID3=$!
sleep 2
$BIN --keyfile "$run_dir/key" --port 8004 --replication-port 9004 --peer 127.0.0.1:9001 --data-dir "$run_dir"/node4 > "$run_dir"/node4.log 2>&1 &
PID4=$!
sleep 5

echo "Cluster PIDs: $PID1 $PID2 $PID3 $PID4"

# Create database and sharded collection with 3 shards
echo "Creating database and 3-shard collection..."
curl -s -u admin:admin -X POST http://localhost:8001/_api/database \
  -H "Content-Type: application/json" -d '{"name": "testdb"}' > /dev/null

curl -s -u admin:admin -X POST http://localhost:8001/_api/database/testdb/collection \
  -H "Content-Type: application/json" -d '{"name": "users", "numShards": 3, "replicationFactor": 2}' > /dev/null

sleep 3

# Insert test documents
echo "Inserting 1000 test documents..."
for i in $(seq 1 1000); do
  curl -s -u admin:admin -X POST \
    "http://localhost:8001/_api/database/testdb/document/users" \
    -H "Content-Type: application/json" \
    -d "{\"_key\": \"user_$i\", \"name\": \"User $i\", \"data\": \"Some test data for user $i\"}" > /dev/null &
  requests+=("$!")
  if (( i % 50 == 0 )); then wait_requests; fi
done
wait_requests

sleep 5

# Check document count before resharding
echo "Document count before resharding:"
COUNT_BEFORE=$(curl -s -u admin:admin "http://localhost:8001/_api/database/testdb/collection/users/stats" | jq -r '.document_count // 0')
echo "Documents: $COUNT_BEFORE"

# Trigger resharding from 3 to 4 shards
echo "Triggering resharding from 3 to 4 shards..."
curl -s -u admin:admin -X PUT "http://localhost:8001/_api/database/testdb/collection/users" \
  -H "Content-Type: application/json" \
  -d '{"numShards": 4, "replicationFactor": 2}' > /dev/null

echo "Waiting for resharding to complete (this may take time)..."
sleep 30

# Check document count after resharding
echo "Document count after resharding:"
COUNT_AFTER=$(curl -s -u admin:admin "http://localhost:8001/_api/database/testdb/collection/users/stats" | jq -r '.document_count // 0')
echo "Documents: $COUNT_AFTER"

if [ "$COUNT_BEFORE" != "$COUNT_AFTER" ]; then
  echo "ERROR: Document count changed from $COUNT_BEFORE to $COUNT_AFTER!"
  echo "This indicates data loss during resharding."
else
  echo "SUCCESS: Document count remained stable at $COUNT_AFTER"
fi

# Check for any errors in logs
echo ""
echo "Checking logs for errors..."
for node in 1 2 3 4; do
  echo "Node $node errors:"
  grep -i "error\|fail" "$run_dir"/node${node}.log | tail -5 || echo "No errors found"
  echo ""
done

# Check sharding status
echo "Final sharding status:"
curl -s -u admin:admin "http://localhost:8001/_api/database/testdb/collection/users/sharding" | jq .

# Cleanup


echo "Test complete."
