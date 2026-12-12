#!/bin/bash
# Simpler test - create collection and verify shard config

set -e
cd "$(dirname "$0")/.."

BIN="./target/debug/solidb"
export SOLIDB_ADMIN_PASSWORD="admin"

source scripts/test_node_helpers.sh

echo "Starting single node..."
$BIN --host 127.0.0.1 --keyfile "$TEST_DIR/key" --port 7010 --data-dir "$TEST_DIR"/n1 > "$TEST_DIR"/n1.log 2>&1 &
PID1=$!
sleep 3
check_node "$PID1"

echo "Creating database..."
curl -s -X POST "http://admin:admin@127.0.0.1:7010/_api/database" \
    -H "Content-Type: application/json" \
    -d '{"name": "testdb"}'
echo ""

echo "Creating sharded collection..."
curl -s -X POST "http://admin:admin@127.0.0.1:7010/_api/database/testdb/collection" \
    -H "Content-Type: application/json" \
    -d '{"name": "users", "numShards": 3, "replicationFactor": 2}'
echo ""

sleep 1

echo "Checking stats..."
curl -s "http://admin:admin@127.0.0.1:7010/_api/database/testdb/collection/users/stats" | jq '.sharding'
echo ""

echo "Log entries about shard config:"
grep -E "(shard|SHARD)" "$TEST_DIR"/n1.log || echo "No shard entries found"

echo "Done!"
