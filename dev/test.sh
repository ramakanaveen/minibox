#!/bin/sh
# Build everything and run the full test suite inside Linux (with a local Redis):
# the Python runtime's tests (pytest, via uv), then every Rust test.
# Extra arguments go to `cargo test`.
. "$(dirname "$0")/common.sh"
run sh -c 'redis-server --daemonize yes --save "" --appendonly no >/dev/null \
  && (cd /src/runtime && UV_PROJECT_ENVIRONMENT=/opt/runtime-test/.venv uv run --frozen --no-sync pytest -q -p no:cacheprovider tests) \
  && cargo build --release \
  && REDIS_URL=redis://127.0.0.1:6379 cargo test --release "$@"' sh "$@"
