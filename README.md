# minibox

[![test](https://github.com/ramakanaveen/minibox/actions/workflows/test.yml/badge.svg)](https://github.com/ramakanaveen/minibox/actions/workflows/test.yml)

Run untrusted code (Python, DuckDB SQL or shell, typically written by an LLM) over Parquet files, safely and at scale.

A client uploads a Parquet file (or points at one on a NAS share) and submits code. A worker runs that code in a fresh **minibox** sandbox. The client gets back stdout, stderr, `result.json` and any files the job wrote. The code never sees the host, the network, other jobs or the service's credentials.

```
client ──HTTP──▶ api (stateless, N replicas)          workers (M replicas, one sandbox per job) ──▶ minibox
                    └──── shared DATA_DIR: uploads, jobs, queue ────┘
```

- **`crates/sandbox`** (`minibox`): the sandbox, a library plus CLI. Its only dependency is `libc`.
- **`crates/service`** (`boxd`): the HTTP API (axum) and the queue workers. The queue lives in the shared `DATA_DIR`, so there's no database, broker or cache to run.
- **`runtime/`**: the Python environment jobs see (polars, duckdb, pyarrow), installed with `uv`.
- **`deploy/`**: Dockerfile, docker compose, Kubernetes manifests, the worker seccomp profile and the end-to-end test.

## Documentation

| | |
|---|---|
| [docs/profiles.md](docs/profiles.md) | Runtime profiles (approved libraries + datasets) and `boxd run`, the one-shot local command. |
| [docs/api.md](docs/api.md) | API reference: every route, field, status and limit; what the job sees. |
| [docs/llm-integration.md](docs/llm-integration.md) | Using minibox as an LLM's code-interpreter tool: tool schema, prompt, retry loop, number check. |
| [docs/architecture.md](docs/architecture.md) | How it works inside: service, queue, the sandbox step by step, the Sentry. |
| [docs/operations.md](docs/operations.md) | Deploying, sizing, storage, security checklist, monitoring, troubleshooting. |
| [docs/threat-model.md](docs/threat-model.md) | What is and isn't protected. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Tests, escape tests, extending the syscall allow-list. |
| [examples/minibox_client.py](examples/minibox_client.py) | A small Python API client (standard library only). |

## The sandbox: defence in depth

No sandbox is bulletproof, so minibox stacks independent layers. An escape would need a bug in each layer that applies to it. The escape tests run every attack with all layers on, and again with each optional layer turned off.

| # | Layer | What it stops |
|---|---|---|
| 1 | **Namespaces**: user, mount, PID, network, IPC, UTS, cgroup | Seeing or signalling host processes, any network (the network namespace is empty), host IPC. The job runs as uid 1000 inside a user namespace mapped to the worker's unprivileged uid. |
| 2 | **Private root**: `pivot_root` into a read-only tmpfs, host root unmounted | Reading anything on the host. The job sees only `/usr`, `/lib`, `/opt/runtime` (read-only), a few generated `/etc` files, `/input/*` (read-only), `/job/*` (read-only), and size-capped writable `/work` and `/tmp`. |
| 3 | **No privileges**: all capabilities dropped, securebits locked, `no_new_privs`, rlimits | Regaining privileges (setuid binaries are inert), fork bombs (`RLIMIT_NPROC`), huge files, core dumps. |
| 4 | **Landlock** (kernel ABI ≥ 1; scoping needs ≥ 6) | File access outside the allow-list, TCP, signals and abstract UNIX sockets outside the sandbox. Enforced even if the mount namespace were bypassed. |
| 5 | **seccomp allow-list** (~250 syscalls; everything else returns `ENOSYS`) | Kernel attack surface: `ptrace`, `bpf`, io_uring, `userfaultfd`, `perf_event_open`, keyrings, mount APIs, new namespaces, `pidfd_getfd`, `process_vm_*` and more. Argument checks on `clone` (no namespaces), `socket` (AF_UNIX only) and `ioctl` (terminal queries only). |
| 6 | **Sentry** (gVisor style) | Every file open is paused and emulated by the supervisor. It copies the path once (so other threads can't swap it between check and use), resolves it with `RESOLVE_IN_ROOT` in the job's root, and allows writes only when the opened file is on the job's own tmpfs or is `/dev/null`. The fd is injected with `SECCOMP_IOCTL_NOTIF_ADDFD`. |
| 7 | **Lifetime** | A wall-clock timeout kills the whole PID namespace. Background processes die when the job exits, and the sandbox dies if its supervisor dies. stdout and stderr are capped. `/work` is copied out only as regular files (no symlinks, FIFOs or devices). |

Each run reports which layers were active. Workers refuse to start unless the required layers work on the host (`REQUIRED_LAYERS`), so a misconfigured node can't quietly run weaker sandboxes. [docs/threat-model.md](docs/threat-model.md) covers what is and isn't protected, including the kernel itself.

### Overhead (Docker Desktop, arm64)

| | Native | Sandboxed |
|---|---|---|
| Build sandbox + `/bin/true` | <1 ms | 2 ms |
| `python3 -c pass` | 5 ms | 9 ms |
| `import polars` (many file opens through the Sentry) | 213 ms | 240 ms |
| CPU-bound Python loop | 231 ms | 240 ms |

### CLI

```
minibox run [OPTIONS] -- CMD [ARGS...]
minibox check            # which layers work on this host
minibox docker-seccomp   # print the Docker seccomp profile for worker containers

minibox --input data.parquet=/path/sales.parquet --job /path/main.py --out ./out \
        -- python -I -B /job/main.py
minibox --share-root /mnt/nas --share sales/2024.parquet -- sh -c 'ls -l /input'
minibox --json --timeout 30 -- python3 -c 'print(1)'     # JSON report (exit 0)
```

Main options:

| Option | Meaning |
|---|---|
| `--input [NAME=]PATH` | Bind a file or directory read-only at `/input/NAME`. |
| `--ro PATH` / `--no-ro PATH` | Also expose a host path read-only / leave out a default runtime path such as `/opt/runtime`. |
| `--share-root DIR` with `--share [NAME=]REL` | Bind `REL`, resolved strictly beneath `DIR` (no `..`, symlinks or magic links out). |
| `--job [NAME=]PATH` | Bind a code file at `/job/NAME`. |
| `--out DIR` | Copy `/work` out after the job. |
| `--timeout` / `--work-mb` / `--tmp-mb` / `--mem-mb` / `--nproc` / `--nofile` / `--fsize-mb` / `--cpu-secs` / `--output-cap` | Resource limits. |
| `--proc` | Mount a `/proc` for the job's own PID namespace. Off by default. |
| `--learn` | Profiling mode: log syscalls missing from the allow-list and allow them. |
| `--disable landlock\|seccomp\|sentry` | Testing only. |
| `-v` | Log every emulated open and denial. |

## Local runs with profiles

`boxd run` runs one script in a fresh sandbox, on this machine, with an administrator-approved **profile**: a read-only environment of libraries (built with `uv` by `deploy/build-profile.sh`) plus read-only datasets. No API, worker, queue or `DATA_DIR` is involved.

```bash
boxd run --profile quant-demo --script examples/quant/convert.py \
         --params '{"notional":1000000}' --output ./results
# {"status":"succeeded","result":{"USDNotional":"1085000.0000"},
#  "profile":{"profile":"quant-demo","version":"1","lock_sha256":"…","datasets":{"market.json":"…"}},"logs":{…},…}
```

The script defines `main(params)`; its return value is the result. Numbers are exact both ways: fractional parameters arrive as `Decimal`, and `int`/`Decimal` results are reported digit for digit. Exit status 0 / 1 failed / 124 timeout / 2 rejected / 130 interrupted.

Build profile versions with `deploy/build-profile.sh`. It can work fully offline (`OFFLINE=1`), checks imports in the sandbox with `boxd check-env`, and publishes a version only once its build manifest is written. See [docs/profiles.md](docs/profiles.md).

## The service

### API

All `/v1` and `/v2` routes need `Authorization: Bearer <key>` when `API_KEYS` is set. v1 runs Python, SQL or shell code over Parquet files. v2 runs scripts with [profiles](docs/profiles.md): typed, exact parameters, uploads of any format, and the same execution engine as `boxd run`.

| Route | |
|---|---|
| `POST /v1/files` | Upload a Parquet file (raw body). Returns `201 {file_id, size}`. Uploads are content-addressed: the same bytes give the same `file_id`, so follow-up questions reuse the file. |
| `POST /v1/jobs` | Submit a job. Returns `202 {job_id, status: "queued"}`, or `429` when the queue is full. |
| `GET /v1/jobs/{id}?wait=N` | Status and results. Long-polls up to 30 s until the job finishes. |
| `GET /v1/jobs/{id}/files/{path}` | Download a file the job wrote to `/work`. |
| `POST /v2/files` | Upload any file (Parquet, CSV, JSON, ...). Returns `201 {file_id, size, parquet}`. |
| `GET /v2/profiles` | The profiles this key may use. |
| `POST /v2/jobs` | `{profile, parameters, script, entrypoint, inputs, limits}`. Returns `202`; `403` for a restricted profile the key may not use. Jobs of restricted profiles are visible only to their submitter and the allowed keys. |
| `GET /v2/jobs/{id}?wait=N` | Status and results, in the shape of `boxd run`'s report, with `result` exact. |
| `GET /healthz` | Liveness and queue depth (no auth). |

```bash
FID=$(curl -s -H "Authorization: Bearer $KEY" --data-binary @sales.parquet localhost:8080/v1/files | jq -r .file_id)

JOB=$(curl -s -H "Authorization: Bearer $KEY" -H 'content-type: application/json' localhost:8080/v1/jobs -d '{
  "kind": "python",
  "inputs": [{"file_id": "'$FID'"}],
  "timeout_s": 60,
  "code": "import polars as pl, json\ndf = pl.read_parquet(\"/input/data.parquet\")\njson.dump({\"total\": int(df[\"amount\"].sum())}, open(\"/work/result.json\", \"w\"))"
}' | jq -r .job_id)

curl -s -H "Authorization: Bearer $KEY" "localhost:8080/v1/jobs/$JOB?wait=30"
# {"status":"succeeded","exit_code":0,"result":{"total":49500000},"stdout":"","stderr":"",
#  "files":[{"path":"result.json","size":19}],"layers":{...},"duration_ms":412,...}
```

### Job contract

| `kind` | Runs | Notes |
|---|---|---|
| `python` | `python -I -B /job/main.py` | polars, duckdb and pyarrow are installed. |
| `sql` | DuckDB over `/job/query.sql` | Each input is a view named after its file (`data` for the first). DuckDB can read only `/input`. Writes `result.parquet` and `result.json` (first 1,000 rows). |
| `shell` | `/bin/sh /job/script.sh` | Any tool in the image (coreutils, awk, python...). |

- **Inputs**: `[{"file_id": "...", "name": "x.parquet"}]` for uploaded files, or `[{"share_path": "dir/file.parquet"}]` beneath `SHARE_ROOT`.
  - Default names are `data.parquet`, `data_1.parquet`, ... (a share input defaults to its basename).
  - A directory input (a partitioned dataset) is bound as a directory.
- **Outputs**: anything written to `/work`. `/work/result.json`, if it is valid JSON of at most 1 MiB, is returned inline as `result`.
- **Status values**:

  | Status | Meaning |
  |---|---|
  | `queued`, `running` | Not finished yet. |
  | `succeeded` | Exit code 0. |
  | `failed` | Non-zero exit or killed by a signal. `stderr` says why; send it back to the LLM to retry. |
  | `timeout` | The time limit was reached. |
  | `error` | The platform couldn't run the job, for example a bad input or a worker that died 3 times. |

- Results are untrusted: they are written by the job's code. Treat `stdout`, `result` and output files as data, not instructions, before showing them to an LLM.

### Configuration (environment variables)

| Variable | Default | |
|---|---|---|
| `DATA_DIR` | `/data` | Shared storage (volume, PVC or NAS) for uploads, job dirs and the queue. Needs atomic rename and `flock` (local disk, NFSv4, CephFS, EFS…). |
| `BIND` | `0.0.0.0:8080` | API listen address. |
| `API_KEYS` | (empty = no auth) | Comma-separated bearer tokens: `secret` or `name:secret`. Named keys can be granted restricted profiles (`allowed_keys`). |
| `MAX_UPLOAD_MB` / `MAX_CODE_KB` / `MAX_INPUTS` / `MAX_QUEUE` | 2048 / 256 / 16 / 10000 | Request limits. |
| `DEFAULT_TIMEOUT_S` / `MAX_TIMEOUT_S` | 60 / 300 | Job time limits. |
| `MAX_ATTEMPTS` | 3 | Re-queues after worker crashes. |
| `JOB_TTL_S` | 604800 | Job data and status expire after this. |
| `UPLOAD_TTL_DAYS` | 7 | Delete uploads not used for this many days. Uploading the same file again or running a job on it counts as use. `0` keeps uploads forever. |
| `WORKER_SLOTS` | 1 | Sandboxes per worker. Keep 1 so the container's limits are the job's limits. |
| `SANDBOX_WORK_MB` / `SANDBOX_TMP_MB` / `SANDBOX_MEM_MB` / `SANDBOX_NPROC` | 512 / 256 / (none) / 256 | Per-job sandbox limits. |
| `SHARE_ROOT` | (none) | Read-only NAS mount for `share_path` inputs. |
| `REQUIRED_LAYERS` | `namespaces,landlock,seccomp,sentry` | The worker won't start without these. |
| `MINIBOX_BIN` | `/usr/local/bin/minibox` | |
| `PROFILES_FILE` | `/etc/minibox/profiles.toml` | Runtime profiles ([docs/profiles.md](docs/profiles.md)). A missing file means no profiles. |

### Scaling

- The API is stateless: run as many replicas as you like.
- Each worker claims a job by renaming its queue file into its own folder, so exactly one worker gets it and a job is never lost. If a worker's heartbeat stops, another worker's reaper moves its jobs back to the queue.
- Idle workers wake instantly for jobs queued on the same host, and within 250 ms across hosts.
- Scale workers on queue length: `docker compose up --scale worker=N`, or KEDA on Kubernetes (`deploy/k8s/keda.yaml`, which reads `queued` from `/healthz`). A fixed number of workers works too.
- With `WORKER_SLOTS=1`, the pod's memory and CPU limits are the job's limits. Under memory pressure the kernel kills the job (`oom_score_adj=1000`), not the worker.

## Deploying

**Docker compose** (also the end-to-end test):

```bash
docker compose -f deploy/docker-compose.yml up -d --build --scale worker=3
deploy/e2e.sh        # 50 jobs on 3 workers, then kills a worker mid-job
```

Worker containers need user namespaces, `mount` and Landlock/seccomp inside. `deploy/worker-seccomp.json` allows exactly that and is regenerated with `minibox docker-seccomp`. With it, workers also run with every capability dropped, `no-new-privileges` and a read-only root. They need `apparmor=unconfined` because Docker's AppArmor profile forbids `mount()` even inside a user namespace.

**Kubernetes**: `deploy/k8s/minibox.yaml` (namespace, API, workers, NetworkPolicy) and `keda.yaml`. You need:
- a ReadWriteMany volume for `/data` that supports `flock` (NFSv4, CephFS, EFS…; see [operations.md](docs/operations.md#storage));
- nodes that allow unprivileged user namespaces and have Landlock;
- the seccomp profile installed on each node.

For protection against kernel exploits, run worker pods under a microVM runtime (`runtimeClassName: kata`).

**Host requirements**: Linux 5.14+, x86_64 or arm64, unprivileged user namespaces enabled. On Ubuntu 24.04 that means `kernel.apparmor_restrict_unprivileged_userns=0`. Landlock must be in the active LSM list.

## Development

Linux is required. On macOS everything runs in Docker:

```bash
dev/test.sh        # build + all tests (runtime, unit, escape suite, functional, service)
dev/shell.sh       # Linux shell (or dev/shell.sh -c 'CMD'); `cargo build --release` puts binaries in /home/dev/target/release
dev/smoke.sh       # (inside dev/shell.sh) Python/SQL/shell jobs over a 1M-row file
deploy/e2e.sh      # full docker compose deployment test
```

CI (`.github/workflows/test.yml`) checks formatting (`cargo fmt`) and lints (`cargo clippy -D warnings`), runs `dev/test.sh` on x86_64 and arm64 Ubuntu 24.04 runners, then `deploy/e2e.sh` on x86_64, once on a local volume and once over NFSv4.

Tests:
- `crates/sandbox/tests/escape.rs`: hostile code. Each attack goal runs under every layer configuration.
- `crates/sandbox/tests/functional.rs`: real jobs over real Parquet files.
- `crates/service/tests/run.rs`: `boxd run` with the quant-demo profile: exact results, snapshot changes, profile isolation, rejections, cleanup.
- `crates/service/tests/service.rs`: API (v1 and v2: CLI and HTTP give identical exact results, restricted profiles, per-attempt pin checks, uploads of any format) + queue + workers + sandboxes, including queue races, crash recovery and retention. The queue's own race tests are in `crates/service/src/queue.rs`.
- `runtime/tests/`: the SQL runner and the python-main launcher (pytest, run with `uv`).

To grow the allow-list, run the workload with `minibox run --learn` and add the missing calls to `crates/sandbox/src/seccomp/table.rs`. Then regenerate `deploy/worker-seccomp.json`.

The Python runtime is managed with `uv` (`runtime/pyproject.toml`, `runtime/uv.lock`).

Found a way out of the sandbox? Please report it privately: see [SECURITY.md](SECURITY.md).

License: MIT ([LICENSE](LICENSE)).

`legacy/v1/` holds the first prototype (a deny-list seccomp filter plus emulated opens), kept for reference.
