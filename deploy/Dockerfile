# Multi-stage image for minibox.
#   dev     - Rust toolchain + Python runtime, used by dev/shell.sh and dev/test.sh
#   build   - compiles the release binaries
#   runtime - slim image that runs `boxd api` or `boxd worker`
#   runtime-demo - runtime + the demo profiles (used by deploy/e2e.sh); real
#             deployments mount their own profiles instead (docs/profiles.md)

# ---- Python environment that sandboxed jobs see (/opt/runtime) -------------
FROM rust:1-bookworm AS dev
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=ghcr.io/astral-sh/uv:0.5.11 /uv /uvx /usr/local/bin/
ENV UV_PYTHON_PREFERENCE=only-system \
    UV_PROJECT_ENVIRONMENT=/opt/runtime/.venv \
    UV_LINK_MODE=copy
COPY runtime/pyproject.toml runtime/uv.lock runtime/sql_runner.py /opt/runtime/
# The sandbox runtime gets only the job dependencies; the runtime's own tests
# (pytest, dev group) get a separate venv that never reaches the runtime image.
RUN cd /opt/runtime && uv sync --frozen --no-cache --no-dev \
 && UV_PROJECT_ENVIRONMENT=/opt/runtime-test/.venv uv sync --frozen --no-cache
# The demo runtime profiles (examples/quant, examples/tables), used by the tests and by
# `boxd run --profile quant-demo` in dev/shell.sh. Built with uv like any profile;
# the import check runs in the tests (sandboxes can't run inside docker build).
COPY deploy/build-profile.sh /usr/local/bin/build-profile
COPY examples/quant /tmp/quant
RUN SKIP_IMPORT_CHECK=1 build-profile /tmp/quant/profile /opt/minibox-profiles/quant-demo/1 QuantLib \
 && mkdir -p /srv/minibox-snapshots/demo-001 /etc/minibox \
 && cp /tmp/quant/snapshots/demo-001/market.json /srv/minibox-snapshots/demo-001/ \
 && cp /tmp/quant/profiles.toml /etc/minibox/profiles.toml \
 && rm -rf /tmp/quant
# tables-demo (examples/tables): pyarrow only, for ordinary CSV + Parquet scripts.
COPY examples/tables/profile /tmp/tables-profile
COPY examples/tables/profiles.toml /tmp/tables-profiles.toml
RUN SKIP_IMPORT_CHECK=1 UV_CACHE_DIR=/tmp/uv-cache build-profile /tmp/tables-profile /opt/minibox-profiles/tables-demo/1 pyarrow \
 && { echo; cat /tmp/tables-profiles.toml; } >> /etc/minibox/profiles.toml \
 && rm -rf /tmp/tables-profile /tmp/tables-profiles.toml /tmp/uv-cache
RUN rustup component add rustfmt clippy
RUN useradd -m -u 1000 dev \
 && chown -R dev /usr/local/cargo \
 && mkdir -p /home/dev/target && chown dev /home/dev/target
USER dev
ENV CARGO_TARGET_DIR=/home/dev/target
WORKDIR /src

# ---- release build -----------------------------------------------------------
FROM dev AS build
COPY --chown=dev . /src
RUN cargo build --release --locked

# ---- runtime -----------------------------------------------------------------
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 ca-certificates tini \
 && rm -rf /var/lib/apt/lists/*
COPY --from=dev /opt/runtime /opt/runtime
COPY --from=build /home/dev/target/release/minibox /home/dev/target/release/boxd /usr/local/bin/
RUN useradd -m -u 1000 box && mkdir -p /data && chown box /data
USER box
ENV DATA_DIR=/data MINIBOX_BIN=/usr/local/bin/minibox
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/boxd"]

# ---- runtime + the demo profile (deploy/e2e.sh) -------------------------------
# Profiles are deployment data: production images mount PROFILES_FILE, the
# environments and the snapshots read-only into the API and the workers.
FROM runtime AS runtime-demo
COPY --from=dev /opt/minibox-profiles /opt/minibox-profiles
COPY --from=dev /srv/minibox-snapshots /srv/minibox-snapshots
COPY --from=dev /etc/minibox/profiles.toml /etc/minibox/profiles.toml
