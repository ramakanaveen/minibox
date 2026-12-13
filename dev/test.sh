#!/bin/sh
# Build everything and run the full test suite inside Linux:
# the Python runtime's tests (pytest, via uv), then every Rust test.
# No services are needed. Extra arguments go to `cargo test`.
. "$(dirname "$0")/common.sh"
run sh -c '(cd /src/runtime && UV_PROJECT_ENVIRONMENT=/opt/runtime-test/.venv uv run --frozen --no-sync pytest -q -p no:cacheprovider tests) \
  && cargo build --release \
  && cargo test --release "$@"' sh "$@"
