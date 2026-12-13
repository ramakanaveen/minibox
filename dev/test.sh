#!/bin/sh
# Build everything and run the full test suite inside Linux (with a local Redis).
. "$(dirname "$0")/common.sh"
run sh -c 'redis-server --daemonize yes --save "" --appendonly no >/dev/null \
  && cargo build --release \
  && REDIS_URL=redis://127.0.0.1:6379 cargo test --release "$@"' sh "$@"
