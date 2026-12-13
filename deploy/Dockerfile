# Multi-stage image for minibox.
#   dev     - Rust toolchain + Python runtime + redis, used by dev/shell.sh and dev/test.sh
#   build   - compiles the release binaries
#   runtime - slim image that runs `boxd api` or `boxd worker`

# ---- Python environment that sandboxed jobs see (/opt/runtime) -------------
FROM rust:1-bookworm AS dev
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 redis-server curl \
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
