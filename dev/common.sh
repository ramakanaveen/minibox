# Shared by shell.sh and test.sh.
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
        -v minibox-target:/home/dev/target \
        "$IMAGE" "$@"
}
