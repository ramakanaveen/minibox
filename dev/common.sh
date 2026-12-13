# Shared by shell.sh and test.sh.
# Cargo's build output lives in the Docker volume minibox-target, or in the
# host directory MINIBOX_TARGET (an absolute path; CI caches it between runs).
# MINIBOX_CARGO_REGISTRY optionally keeps downloaded crates the same way.
ROOT=$(cd "$(dirname "$0")/.." && pwd)
IMAGE=minibox-dev
docker build -q --target dev -t "$IMAGE" -f "$ROOT/deploy/Dockerfile" "$ROOT" >/dev/null || exit 1
# seccomp/apparmor=unconfined: Docker's default profiles block the namespace,
# mount and pidfd calls the sandbox needs; minibox installs its own, stricter
# filter for every job. systempaths=unconfined lets tests mount a fresh /proc.
run() {
    docker run --rm ${TTY:-} \
        --security-opt seccomp=unconfined \
        --security-opt apparmor=unconfined \
        --security-opt systempaths=unconfined \
        --memory=4g \
        -v "$ROOT":/src \
        -v "${MINIBOX_TARGET:-minibox-target}":/home/dev/target \
        ${MINIBOX_CARGO_REGISTRY:+-v "$MINIBOX_CARGO_REGISTRY":/usr/local/cargo/registry} \
        "$IMAGE" "$@"
}
