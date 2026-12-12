#!/bin/bash
# Benchmark scatter-gather performance on sharded collection
# Tests the improvement from parallel shard queries

set -e

SCRIPT_DIR=$(dirname "$0")
cd "$SCRIPT_DIR/.."

BIN="./target/debug/solidb"
ITERATIONS=${ITERATIONS:-10}

# Build first
echo "Building..."
cargo build --quiet 2>/dev/null

source scripts/test_node_helpers.sh

echo "Starting 3-node cluster..."
export SOLIDB_ADMIN_PASSWORD="admin"

$BIN --host 127.0.0.1 --keyfile "$TEST_DIR/key" --port 8001 --replication-port 9001 --data-dir "$TEST_DIR"/n1 > "$TEST_DIR"/n1.log 2>&1 &
PID1=$!
$BIN --host 127.0.0.1 --keyfile "$TEST_DIR/key" --port 8002 --replication-port 9002 --peer 127.0.0.1:9001 --data-dir "$TEST_DIR"/n2 > "$TEST_DIR"/n2.log 2>&1 &
PID2=$!
$BIN --host 127.0.0.1 --keyfile "$TEST_DIR/key" --port 8003 --replication-port 9003 --peer 127.0.0.1:9001 --data-dir "$TEST_DIR"/n3 > "$TEST_DIR"/n3.log 2>&1 &
PID3=$!
sleep 5
check_node "$PID1"
check_node "$PID2"
check_node "$PID3"

echo "Creating database and collection..."
curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database" \
    -H "Content-Type: application/json" -d '{"name": "benchdb"}' > /dev/null

curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/collection" \
    -H "Content-Type: application/json" \
    -d '{"name": "bench_coll", "numShards": 3, "replicationFactor": 2}' > /dev/null

# Replicate to other nodes workaround
sleep 2
curl -s -X POST "http://admin:admin@127.0.0.1:8002/_api/database/benchdb/collection" \
    -H "Content-Type: application/json" \
    -d '{"name": "bench_coll", "numShards": 3, "replicationFactor": 2}' > /dev/null
curl -s -X POST "http://admin:admin@127.0.0.1:8003/_api/database/benchdb/collection" \
    -H "Content-Type: application/json" \
    -d '{"name": "bench_coll", "numShards": 3, "replicationFactor": 2}' > /dev/null

echo "Generating documents..."
# Generate 3000 docs (1000 per shard)
for i in $(seq 1 3000); do
    echo "{\"_key\": \"doc$i\", \"value\": \"x$i\", \"num\": $i}" >> "$TEST_DIR"/docs.jsonl
done

echo "Importing documents..."
curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/collection/bench_coll/import" \
    -F "file=@$TEST_DIR/docs.jsonl" > /dev/null

echo "Import done. Waiting 2s for replication..."
sleep 2

echo ""
echo "=============================================="
echo "  Scatter-Gather Benchmark Results"
echo "  ($ITERATIONS iterations per query)"
echo "=============================================="
echo ""

# Benchmark queries
echo "📊 Query: LIMIT 20 (first page)"
total_time=0
for i in $(seq 1 $ITERATIONS); do
    start=$(date +%s%N)
    curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/cursor" \
        -H "Content-Type: application/json" \
        -d '{"query": "FOR doc IN bench_coll LIMIT 20 RETURN doc"}' > /dev/null
    end=$(date +%s%N)
    ((total_time+=($end - $start)/1000000))
done
avg=$((total_time / ITERATIONS))
echo "   Average time: ${avg}ms"

echo ""
echo "📊 Query: LIMIT 20 OFFSET 1000"
total_time=0
for i in $(seq 1 $ITERATIONS); do
    start=$(date +%s%N)
    curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/cursor" \
        -H "Content-Type: application/json" \
        -d '{"query": "FOR doc IN bench_coll LIMIT 20 OFFSET 1000 RETURN doc"}' > /dev/null
    end=$(date +%s%N)
    ((total_time+=($end - $start)/1000000))
done
avg=$((total_time / ITERATIONS))
echo "   Average time: ${avg}ms"

echo ""
echo "📊 Query: LIMIT 20 OFFSET 2000"
total_time=0
for i in $(seq 1 $ITERATIONS); do
    start=$(date +%s%N)
    curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/cursor" \
        -H "Content-Type: application/json" \
        -d '{"query": "FOR doc IN bench_coll LIMIT 20 OFFSET 2000 RETURN doc"}' > /dev/null
    end=$(date +%s%N)
    ((total_time+=($end - $start)/1000000))
done
avg=$((total_time / ITERATIONS))
echo "   Average time: ${avg}ms"

echo ""
echo "📊 Query: RETURN all (no LIMIT)"
total_time=0
for i in $(seq 1 $ITERATIONS); do
    start=$(date +%s%N)
    curl -s -X POST "http://admin:admin@127.0.0.1:8001/_api/database/benchdb/cursor" \
        -H "Content-Type: application/json" \
        -d '{"query": "FOR doc IN bench_coll RETURN doc"}' > /dev/null
    end=$(date +%s%N)
    ((total_time+=($end - $start)/1000000))
done
avg=$((total_time / ITERATIONS))
echo "   Average time: ${avg}ms"

echo ""
echo "=============================================="
echo "  Cleanup..."
# Cleanup
echo "Done!"
