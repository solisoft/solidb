#!/bin/bash
set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
HURL_DIR="$SCRIPT_DIR"

cd "$PROJECT_ROOT"

echo "=== SDBQL Hurl Test Runner ==="

ADMIN_PASSWORD="admin123"

# The server to test: SOLIDB_BIN (CI passes the one it built), else the
# debug binary, built if missing.
SOLIDB_BIN=${SOLIDB_BIN:-./target/debug/solidb}
if [ ! -f "$SOLIDB_BIN" ]; then
    echo "Building debug binary..."
    cargo build
else
    echo "Using $SOLIDB_BIN."
fi

# Create temp data directory
TEMP_DIR=$(mktemp -d)
echo "Using temp data dir: $TEMP_DIR"

# Find available port
PORT=$(comm -23 <(seq 49152 65535 | sort) <(ss -tan | awk '{print $4}' | grep -oP '[0-9]+$' | sort -u) | shuf | head -1)
echo "Using port: $PORT"

# Cleanup function
cleanup() {
    echo "Cleaning up..."
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$TEMP_DIR"
}
trap cleanup EXIT

# Start server with admin password
echo "Starting solidb on port $PORT..."
export SOLIDB_ADMIN_PASSWORD="$ADMIN_PASSWORD"
"$SOLIDB_BIN" --host 127.0.0.1 --port "$PORT" --data-dir "$TEMP_DIR" --dev > "$TEMP_DIR.log" 2>&1 &
SERVER_PID=$!

# Wait for server to be ready
echo "Waiting for server to be ready..."
MAX_WAIT=30
WAITED=0
while [ $WAITED -lt $MAX_WAIT ]; do
    if curl -s "http://localhost:$PORT/_api/health" > /dev/null 2>&1; then
        echo "Server is ready!"
        break
    fi
    sleep 1
    WAITED=$((WAITED + 1))
done

if [ $WAITED -ge $MAX_WAIT ]; then
    echo "ERROR: Server failed to start within $MAX_WAIT seconds"
    cat "$TEMP_DIR.log"
    exit 1
fi

# Run hurl tests
echo "Running hurl tests..."
cd "$HURL_DIR"
# Every failing assertion reported, not the first one only.
hurl --test --continue-on-error --variable port="$PORT" sdbql_tests.hurl

echo "=== Tests completed ==="
