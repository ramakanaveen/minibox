#!/bin/sh
# Build everything and run the full test suite inside Linux:
# the Python runtime's tests (pytest, via uv), then every Rust test.
# No services are needed. Extra arguments go to `cargo test`.
# Builds with the `ci` profile (release without LTO, see Cargo.toml).
. "$(dirname "$0")/common.sh"
run sh -c '(cd /src/runtime && UV_PROJECT_ENVIRONMENT=/opt/runtime-test/.venv uv run --frozen --no-sync pytest -q -p no:cacheprovider tests) \
  && cargo build --profile ci \
  && cargo test --profile ci "$@"' sh "$@"
