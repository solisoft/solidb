#!/bin/bash
set -e

cd "$(dirname "$0")"

# Configuration
PORT=9999
ADMIN_USER="admin"
ADMIN_PASSWORD="admin"
DATA_DIR="./test_data_ruby"
PROJECT_ROOT="../.."

echo "Preparing Ruby test environment..."

if ! command -v ruby &> /dev/null; then
    echo "Error: Ruby is not installed."
    exit 1
fi

if ! command -v bundle &> /dev/null; then
    echo "Error: Bundler is not installed."
    exit 1
fi

# Install Dependencies
echo "Installing gems..."
bundle config set --local path 'vendor/bundle'
bundle install --quiet

# 1. Clean up old test data
rm -rf "$DATA_DIR"
mkdir -p "$DATA_DIR"

# 2. Build the server
echo "Building SoliDB..."
cargo build --manifest-path "$PROJECT_ROOT/Cargo.toml" --quiet

# 3. Start the server
SERVER_BIN="$PROJECT_ROOT/target/debug/solidb"
echo "Starting SoliDB on port $PORT..."
# The port and the data directory are flags: the server reads no
# SOLIDB_PORT / SOLIDB_DATA_DIR, so with them it started on 6745 and this
# script waited on $PORT in vain.
SOLIDB_ADMIN_PASSWORD=$ADMIN_PASSWORD RUST_LOG=info "$SERVER_BIN" --port "$PORT" \
    --data-dir "$DATA_DIR" > "$DATA_DIR.server.log" 2>&1 &
SERVER_PID=$!

cleanup() {
    echo "stopping server..."
    kill $SERVER_PID 2>/dev/null || true
    wait $SERVER_PID 2>/dev/null || true
    rm -rf "$DATA_DIR"
}
trap cleanup EXIT

# Wait for server
echo "Waiting for server to start (PID: $SERVER_PID)..."
# Up to 30 s: a debug build on a cold runner takes more than the 3 s this
# loop used to wait.
for i in {1..300}; do
    if nc -z localhost $PORT 2>/dev/null; then
        echo "Server is ready on port $PORT!"
        break
    fi
    sleep 0.1
done

if ! nc -z localhost $PORT 2>/dev/null; then
    echo "Error: Server failed to start on port $PORT"
    exit 1
fi

# 4. Run Tests
echo "Running Ruby Specs..."
export SOLIDB_PORT=$PORT
bundle exec rspec

# The cases every SDK replays (../conformance, card #1233).
echo "Running the shared conformance cases..."
bundle exec ruby spec/conformance.rb

echo "Tests COMPLETED!"
