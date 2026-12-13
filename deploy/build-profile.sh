#!/bin/sh
# Build one version of a runtime profile's environment from a uv project.
#
#   deploy/build-profile.sh SOURCE_DIR ENVIRONMENT_DIR [MODULE...]
#
# SOURCE_DIR       a uv project: pyproject.toml + uv.lock, wheels/ for local or
#                  supplied libraries, and optionally lib/ for native libraries
#                  (copied to ENVIRONMENT_DIR/lib, which runs put on LD_LIBRARY_PATH).
# ENVIRONMENT_DIR  where the version lives: /opt/minibox-profiles/NAME/VERSION.
#                  A finished version is never changed or rebuilt.
# MODULE...        imports to check inside the real sandbox, set up exactly as
#                  for a run (boxd check-env); the profile's `imports` list.
#
# The build ends by writing ENVIRONMENT_DIR/minibox-profile.json, the build
# manifest (name, version, uv.lock hash, Python version, installed packages, a
# digest of their files, wheel and native-library hashes). A version is ready
# only when the manifest exists and the build marker (.minibox-build-in-progress)
# is gone; both happen after the tree is made read-only. The build creates
# ENVIRONMENT_DIR itself and marks it at once, and only a directory carrying
# that marker is ever treated as an interrupted build and replaced: any other
# existing directory is left alone and the build refused. A build interrupted
# after removing the marker but before locking the directory (still writable,
# so runs refuse it) is finished by running the same command again.
#
# Environment:
#   OFFLINE=1           no network: dependencies must all be wheels in the
#                       project (or in UV_FIND_LINKS / the uv cache); no source
#                       builds, no Python downloads (a host Python under /usr
#                       must satisfy requires-python).
#   PROFILE_NAME / PROFILE_VERSION   default: the last two path components.
#   BOXD_BIN            boxd for the import check (default: boxd on PATH); it
#                       needs MINIBOX_BIN like boxd run does.
#   SKIP_IMPORT_CHECK=1 only where sandboxes can't run (docker build); the
#                       manifest then records "import_check": "skipped".
set -eu

[ $# -ge 2 ] || { sed -n '2,34p' "$0" >&2; exit 2; }
src=$(cd "$1" && pwd)
env=${2%/}
shift 2
case "$env" in /*) ;; *) echo "ENVIRONMENT_DIR must be absolute: $env" >&2; exit 2 ;; esac
case "$env" in
    /usr|/usr/*|/bin|/bin/*|/sbin|/sbin/*|/lib*|/opt/runtime|/opt/runtime/*|/tmp|/tmp/*|/var/tmp*|/work*|/input*|/job*|/dev*|/etc*|/proc*)
        echo "$env is shared with, or hidden by, every sandbox; use e.g. /opt/minibox-profiles/NAME/VERSION" >&2
        exit 2 ;;
esac
[ -f "$src/uv.lock" ] || { echo "$src has no uv.lock (run: uv lock)" >&2; exit 2; }
name=${PROFILE_NAME:-$(basename "$(dirname "$env")")}
version=${PROFILE_VERSION:-$(basename "$env")}
manifest=minibox-profile.json
marker=.minibox-build-in-progress

# One builder per version: the lock is held until this script exits.
parent=$(dirname "$env")
mkdir -p "$parent"
exec 9>"$parent/.$version.build-lock"
flock -n 9 || { echo "another build of $env is running" >&2; exit 1; }

if [ -L "$env" ]; then
    echo "$env is a symbolic link; refusing to touch it" >&2
    exit 1
elif [ -f "$env/$marker" ] && [ ! -L "$env/$marker" ]; then
    # Positively identified: a build of ours that never finished (we hold its lock).
    echo "removing an unfinished earlier build of $env" >&2
    chmod -R u+w "$env"
    rm -rf "$env"
elif [ -e "$env/$manifest" ] && [ -n "$(find "$env" -maxdepth 0 -perm /222)" ]; then
    # Interrupted after the marker was removed but before the top directory
    # was locked: everything inside is already read-only; finish publishing.
    # (Only removes write permission; nothing is deleted.)
    find "$env" -mindepth 1 ! -type l -exec chmod a-w {} +
    chmod a-w "$env"
    echo "finished publishing an interrupted build of $env" >&2
    exit 0
elif [ -e "$env/$manifest" ]; then
    echo "$env is already built: versions are immutable; build a new version instead" >&2
    exit 1
elif [ -e "$env" ]; then
    echo "$env exists but is not a minibox profile build; refusing to touch it (remove it yourself, or choose another version)" >&2
    exit 1
fi

# From here on the directory is ours: created by us (mkdir fails if anything
# appeared meanwhile) and marked before anything else is put in it.
mkdir "$env"
: > "$env/$marker"
trap 'echo "build failed; removing $env" >&2; chmod -R u+w "$env" 2>/dev/null; rm -rf "$env"' EXIT
if [ "${OFFLINE:-}" = 1 ]; then
    export UV_OFFLINE=1 UV_NO_BUILD=1 UV_PYTHON_DOWNLOADS=never
fi
(
    cd "$src"
    UV_PROJECT_ENVIRONMENT="$env/.venv" UV_PYTHON_INSTALL_DIR="$env/python" \
        uv sync --frozen --no-dev --no-editable --no-install-project --compile-bytecode
)
cp "$src/uv.lock" "$env/uv.lock"
[ ! -d "$src/lib" ] || cp -R "$src/lib" "$env/lib"

check=passed
if [ $# -eq 0 ]; then
    check=none
elif [ "${SKIP_IMPORT_CHECK:-}" = 1 ]; then
    echo "import check skipped (SKIP_IMPORT_CHECK=1): $*" >&2
    check=skipped
else
    "${BOXD_BIN:-boxd}" check-env "$env" "$@" >&2 || { echo "import check failed: $*" >&2; exit 1; }
fi

# The manifest, written last (atomically): it marks the build complete.
"$env/.venv/bin/python" -I - "$env" "$src" "$name" "$version" "$check" "$@" <<'EOF'
import datetime, hashlib, importlib.metadata as md, json, os, pathlib, platform, sys

env, src, name, version, check, *imports = sys.argv[1:]
env, src = pathlib.Path(env), pathlib.Path(src)

def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()

dists = sorted(md.distributions(), key=lambda d: d.metadata["Name"].lower())
installed = hashlib.sha256()  # digest of every installed file's recorded hash
for d in dists:
    installed.update(f"{d.metadata['Name']}=={d.version}\n".encode())
    installed.update((d.read_text("RECORD") or "").encode())
manifest = {
    "format": 1,
    "profile": name,
    "version": version,
    "lock_sha256": sha(env / "uv.lock"),
    "python": platform.python_version(),
    "packages": {d.metadata["Name"]: d.version for d in dists},
    "installed_sha256": installed.hexdigest(),
    "wheels": {str(p.relative_to(src)): sha(p) for p in sorted(src.glob("wheels/*.whl"))},
    "native_libs": {
        str(p.relative_to(env)): sha(p) for p in sorted((env / "lib").rglob("*")) if p.is_file()
    },
    "imports": imports,
    "import_check": check,
    "built_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
}
(env / ".minibox-profile.json.tmp").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
EOF

# Publish: make everything read-only first (symlinks such as .venv/bin/python
# -> /usr/bin/python3 are not followed), then put the manifest in place,
# remove the marker and lock the top directory. Only then is the version ready.
find "$env" -mindepth 1 ! -type l ! -name "$marker" -exec chmod a-w {} +
mv "$env/.minibox-profile.json.tmp" "$env/$manifest"
rm "$env/$marker"
chmod a-w "$env"
trap - EXIT
echo "built $name version $version at $env (uv.lock sha256 $(sha256sum "$env/uv.lock" | cut -d' ' -f1))"
