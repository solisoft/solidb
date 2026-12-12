#!/usr/bin/env bash
# Source from standalone test scripts before starting any background jobs.
umask 077
TEST_DIR=$(mktemp -d) || exit 1
echo "Test data and logs in $TEST_DIR"
mkdir -p "$TEST_DIR"/{n1,n2,n3}
openssl rand -hex 32 > "$TEST_DIR/key" || exit 1

cleanup_nodes() {
    local pid
    for pid in $(jobs -pr); do
        kill "$pid" 2>/dev/null || true
    done
    wait || true
}
trap cleanup_nodes EXIT
trap 'exit 130' INT TERM

check_node() {
    if ! jobs -pr | grep -Fxq "$1"; then
        echo "Test node $1 exited. Check logs in $TEST_DIR" >&2
        exit 1
    fi
}
