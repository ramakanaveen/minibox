# Architecture

This document explains how minibox works inside: the service, the queue, and how one sandbox is built and torn down. For *why* each layer exists, see [threat-model.md](threat-model.md).

## Contents

- [The service](#the-service)
- [The queue](#the-queue)
- [A job's life](#a-jobs-life)
- [Inside one sandbox](#inside-one-sandbox)
- [The Sentry](#the-sentry)
- [Source map](#source-map)

---

## The service

```
            ┌──────────────── shared DATA_DIR (volume / PVC / NAS) ────────────────┐
            │  files/<sha256>.{parquet,data} jobs/<id>/{spec.json, status.json, job/,│
            │  queue/{pending, claimed,             runs/<attempt>/}               │
            │         workers}           pins/  locks/                             │
            └──────▲─────────────────────────────────────────────▲─────────────────┘
                   │ uploads, job dirs,                          │ claim, read inputs,
                   │ enqueue, read status                        │ write outputs and status
client ──HTTP──▶  boxd api                                  boxd worker ──spawn──▶ minibox run
                (stateless, N)                     (M replicas, WORKER_SLOTS each)  (one sandbox per job)
```

There are only two kinds of process and one shared folder. There is no database, broker or cache.

- **`boxd api`:**
  - validates requests;
  - streams uploads to `DATA_DIR/files/` (content-addressed by SHA-256);
  - writes `jobs/<id>/spec.json` plus the code file;
  - enqueues the job.

  It never runs user code and keeps no state of its own, so you can run any number of replicas behind a load balancer. Any replica can answer any request.
- **`boxd worker`:** claims jobs from the queue and runs each one with the `minibox` CLI. It writes `report.json` and the outputs into the job directory, then commits the outcome to the job's `status.json`. Before it accepts any work it runs `minibox check` and refuses to start if a layer in `REQUIRED_LAYERS` doesn't work on this host.
- **`minibox`:** the sandbox itself, a separate binary whose only dependency is `libc`. The worker runs it with an empty environment, so no service credential can be inherited by a job.
- **`DATA_DIR`:** must be the same storage for the API and every worker. Locally that's a Docker volume; on Kubernetes or OpenShift, a ReadWriteMany volume. It holds uploads, job directories **and the queue**.

`boxd all` runs the API and a worker in one process. With a local disk, that's a complete standalone deployment.

**Profile jobs (v2)** follow the same path, with these differences:
- **Admission:** the API also resolves the profile and records its revision and dataset hashes (`profile` in `spec.json`). It writes `job/script.py` and `job/params.json`, the latter as the caller's exact JSON text.
- **Execution:** the worker re-verifies those pins on every attempt, then runs the job through `exec.rs`, the code `boxd run` uses. That code mounts only the profile's environment (`--no-ro /opt/runtime --ro <environment>`), the datasets and the inputs. Uploads of any format live beside Parquet ones (`files/<sha256>.data`).
- **v1 jobs** still build their arguments in `sandbox.rs`.

## The queue

The queue is a set of directories and files in `DATA_DIR` (`crates/service/src/queue.rs`):

| Path | |
|---|---|
| `queue/pending/<nanos>-<job id>` | One empty file per job waiting for a worker. Names sort oldest first. |
| `queue/claimed/<worker>/<nanos>-<job id>` | Jobs a worker has claimed and not finished. |
| `queue/workers/<worker>` | Heartbeat, rewritten every 5 s. A worker whose file is older than 20 s is dead. |
| `queue/queue.lock` | Lock for admission (the `MAX_QUEUE` check). |
| `queue/chores.lock`, `queue/chore-<name>` | So only one worker per interval runs the reaper or the sweep. |
| `jobs/<id>/status.json` | The job's status fields: `status`, timestamps, `attempts`, `worker`, `attempt` (the current attempt's token), `run` (the token of the attempt whose outcome was committed), `expires_at`. Always replaced whole, atomically (write a temporary file, then rename). |
| `jobs/<id>/.lock` | Serialises every change to that job. |

It relies on two things a POSIX file system guarantees, locally and over NFSv4:
- **`rename` is atomic.** If several workers rename the same pending file, exactly one succeeds.
- **`flock` is exclusive** across processes, and across hosts on NFSv4. minibox also takes an in-process lock first, because on NFS Linux emulates `flock` with per-process POSIX locks that don't separate two threads of one process (`fslock.rs`).

| Step | What happens |
|---|---|
| **Submit** (`enqueue`) | Under `queue.lock`: if `MAX_QUEUE` jobs are pending, refuse (HTTP 429). Otherwise write `status.json` (`status=queued`, with its expiry) and create the pending file. Checking and queueing under one lock means concurrent submissions, from any number of API replicas, can't overshoot the bound. |
| **Claim** | Rename the oldest pending file into `claimed/<worker>/`. Only one worker can win each job. |
| **Start** (`start`) | The worker makes a random attempt token. Under the job's lock: skip jobs that already finished, expired, or were taken back by the reaper (the claim is gone); otherwise increment `attempts` and record `status=running`, `worker` and `attempt=<token>`. |
| **Finish** (`complete`) | Under the job's lock: commit the outcome **only if** `attempt` still equals the caller's token and the job isn't already finished, setting `run=<token>`; then remove the claim. The status is written first, so a crash in between leaves a finished job that the reaper drops, never a lost one. A superseded attempt gets `stale` and its outcome is discarded. |
| **Crash recovery** (`reap`) | Every 10 s, one worker checks every worker with claimed jobs. If its heartbeat is older than 20 s, then for each of its jobs, under that job's lock: drop it if finished or expired; mark it `error` ("worker died N times") if it has used `MAX_ATTEMPTS`; otherwise set `status=queued` and rename it back into `pending/`, keeping its place in line. A job out of attempts is never visible to other workers. |
| **Clean-up** | Once an hour, one worker deletes job directories and temporary uploads older than `JOB_TTL_S`, uploads not used for `UPLOAD_TTL_DAYS` that no unfinished job has pinned (see [operations.md](operations.md#storage)), and pending entries whose job directory is gone. |

**Waking workers.** An idle slot claims as soon as it learns of a job:
- A job queued by the same process (`boxd all`) wakes its slots directly.
- Jobs queued by other processes on the same host are seen through inotify on `queue/pending`, instantly.
- Across hosts, NFS sends no change notifications, so idle slots also look every 250 ms. That's the most a job waits for an idle worker on another host.

**Clocks.** Heartbeat ages are measured with the file server's clock: the reaper writes a probe file and compares its modification time with each heartbeat's. Clock differences between hosts therefore don't matter. Files are opened before their times are read, which makes NFS revalidate its cached attributes.

**Execution is at least once.** If a worker dies before committing, the job runs again. If it was only slow (a missed heartbeat), both attempts may run, but only one can commit. Each attempt writes its report and outputs to its own `jobs/<id>/runs/<token>/` directory, and the API serves only the `run` that committed, so results never mix attempts.

**Retention:**
- A job expires `JOB_TTL_S` after it was queued (`expires_at`, in milliseconds), which is also the longest a job may wait.
- The expiry restarts when the job starts, and again when it finishes, so results are kept `JOB_TTL_S` from completion.
- Writing `status.json` also updates the job directory's modification time, which the hourly sweep uses.
- Nothing recreates an expired job: every change first checks the job is live, and locking never recreates a deleted directory.

If a worker is killed mid-job, the job runs again on another worker roughly 20–30 s later: the heartbeat TTL plus the reaper interval. `deploy/e2e.sh` tests exactly this, on a local volume and over NFS.

**Limits.** Each operation is a few small file operations, so a queue on NFS handles hundreds of submissions a second, far more than a pool of sandboxes can run. Order is FIFO by submission time; across hosts it's approximately FIFO, as clocks set the names.

### Inside a worker

A worker process runs three kinds of task:
- **Slots** (`WORKER_SLOTS`): claim → start → run the sandbox → complete. Each slot is supervised: if it returns an error or panics, it's restarted with exponential backoff (1 s up to 30 s). Start and complete are retried with backoff, so a brief storage outage delays a job instead of killing the slot.
- **Heartbeat**: its own task, so a slow clean-up can never delay it. On `SIGTERM` the slots stop claiming and finish their current jobs, and the heartbeat keeps going **until they're done**. Otherwise the reaper would decide the worker was dead and hand its running job to another worker. A cleanly stopped worker then deletes its heartbeat file.
- **Chores**: the reaper and the hourly sweep (supervised as well).

## A job's life

1. **Upload:** `POST /v1/files` streams the body into `DATA_DIR/tmp/` while hashing it. The API checks for the Parquet magic (`PAR1`) at both ends, then renames the file to `files/<sha256>.parquet`. If that name already exists, the new copy is dropped and the existing file's last-use time is reset.
2. **Submit:** `POST /v1/jobs`:
   - validates the request (see [api.md](api.md));
   - writes `jobs/<id>/spec.json` and `jobs/<id>/job/main.py` (or `query.sql` / `script.sh`);
   - pins the uploads it reads (`pins/<file_id>/<job_id>`, under the upload's lock, re-checking that it exists), so they can't expire before the job finishes;
   - enqueues the job.

   If the queue is full or an upload has vanished, it undoes all of this and refuses the job.
3. **Run:** the worker:
   - claims the job and starts an attempt with a fresh token (see [The queue](#the-queue));
   - creates `jobs/<id>/runs/<token>/`;
   - runs:

     ```
     minibox run --json --timeout T --work-mb … --tmp-mb … --nproc … \
         --input data.parquet=DATA_DIR/files/<sha>.parquet \
         --share-root SHARE_ROOT --share name=REL \
         --job main.py=DATA_DIR/jobs/<id>/job/main.py \
         --out DATA_DIR/jobs/<id>/runs/<token>/out \
         -- python -I -B /job/main.py
     ```

     It uses an outer timeout of T + 60 s as a backstop. For SQL jobs, the input names follow the command in submission order, so the runner knows which input is `data`.
4. **Record:** the worker saves minibox's JSON report as `runs/<token>/report.json`. It maps the run's status to the job status: exited 0 → `succeeded`; non-zero exit or signal → `failed`; `timeout` → `timeout`; setup error → `error`. It then commits the outcome with `complete`. If that commits, it releases the job's upload pins; if the attempt was stale, it deletes its own run directory.
5. **Read:** `GET /v1/jobs/{id}` (on any API replica) merges `status.json` with the committed run's `report.json` and `out/result.json`.

## Inside one sandbox

`minibox run` creates three processes:

```
supervisor (the minibox process, host view)
  └─ init   (pid 1 in the new PID namespace; builds the root, then waits)
       └─ job (drops everything, installs Landlock + seccomp, execs the code)
```

### 1. clone

The supervisor creates pipes for:
- **stdout** and **stderr**;
- a **status** channel: line messages `L <layer>=<value>`, `E <error>`, `X e <code>` / `X s <signal>`;
- a **go** byte;
- a **release** pipe.

It also creates a UNIX socketpair for passing fds. Then it calls raw `clone()` with `CLONE_NEWUSER | NEWNS | NEWPID | NEWNET | NEWIPC | NEWUTS | NEWCGROUP`.

### 2. uid map

The supervisor:
- writes `deny` to the child's `setgroups`;
- maps uid/gid 1000 inside to its own uid outside (a root caller maps to 65534, so a job can never be real root);
- sets `oom_score_adj=1000` so the kernel kills the job first under memory pressure;
- writes the go byte.

### 3. init builds the root (`mounts.rs`)

init runs inside the new mount namespace:

1. It opens every host path it needs: runtime dirs, `/etc` files, inputs, job files, devices.
   - Share inputs are opened with `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` beneath `--share-root`.
   - The opens happen inside init because the kernel only allows bind-mounting from the caller's own mount namespace.
2. It makes `/` recursively private and mounts a small tmpfs as the new root.
3. It bind-mounts the runtime, `/input/*` and `/job/*` read-only (inputs and job files also `noexec`), carrying over locked mount flags. It writes generated `passwd`, `group`, `hosts` and `hostname` files, binds `/dev/{null,zero,urandom,random}`, and mounts size-capped `/work`, `/tmp` and `/dev/shm`.
4. It remounts the new root read-only, calls `pivot_root`, and detaches the old root. From then on the host filesystem isn't reachable by path at all.
5. It sends the supervisor an fd for `/work` over the socketpair, used later for copy-out.
6. It wipes its own inherited argv and environment memory and makes itself non-dumpable. Otherwise `/proc/1/environ` would show the worker's environment to the job. The escape tests found this.
7. It closes every other fd and forks the job.

### 4. The job locks itself down (`privs.rs`, `landlock.rs`, `seccomp/`)

In this order:
1. Connects stdin to `/dev/null` and stdout/stderr to the pipes, calls `setsid`, and changes into `/work`.
2. Sets rlimits: `NPROC`, `NOFILE`, `FSIZE`, `CPU`, `CORE=0`, `MEMLOCK`, `MSGQUEUE=0`, and an optional `AS`.
3. Clears the capability bounding and ambient sets, locks the securebits, and drops all capabilities.
4. Sets `PR_SET_NO_NEW_PRIVS`.
5. Applies Landlock:
   - read and execute everywhere it can see;
   - full access only beneath `/work`, `/tmp` and `/dev/shm`;
   - writes to `/dev/null`;
   - no TCP bind or connect (ABI ≥ 4);
   - signals and abstract UNIX sockets scoped to the sandbox (ABI ≥ 6).
6. Installs the seccomp filter (`seccomp/filter.rs`). Its decisions:

   | Call | Decision |
   |---|---|
   | Wrong architecture, or x32 | Kill. |
   | `openat`, `open`, `creat` | `USER_NOTIF`, so the Sentry handles them. |
   | `openat2`, `clone3` | `ENOSYS`, so libc falls back to the filtered `openat` / `clone`. |
   | Known-dangerous calls (`ptrace`, `bpf`, `io_uring_*`, mount APIs, `unshare`, `setns`, keyrings, `pidfd_*`, `process_vm_*`, …) | `EPERM`. |
   | `clone` | Allowed only without namespace flags. |
   | `socket`, `socketpair` | Allowed only for `AF_UNIX`. |
   | `ioctl` | Only a short list of terminal and `FIONREAD`-style requests. |
   | The allow-list (`seccomp/table.rs`) | Allowed. |
   | Everything else | `ENOSYS`. |

   The filter's notification fd is sent to the supervisor over the socketpair.
7. `execve`s the command, searching `PATH`.

Each step reports itself over the status pipe, so the final report says exactly which layers were active.

### 5. Supervise

The supervisor `poll`s stdout, stderr, the status pipe, the socketpair and the seccomp notification fd:
- **Output:** stdout and stderr are captured up to `--output-cap`, and the rest is drained and discarded.
- **Opens:** notifications go to the Sentry (next section).
- **Timeout:** when the deadline passes, it sends SIGKILL to init. Killing pid 1 of a PID namespace kills every process in it, including backgrounded and double-forked ones.
- **Supervisor death:** both init and the job have `PR_SET_PDEATHSIG=SIGKILL`, so if the supervisor dies, the sandbox dies with it.

### 6. Tear down

1. When the job exits, init kills everything else in the namespace and reports the exit status (`X …`), then blocks on the release pipe.
2. With every job process dead but the mount namespace still alive, the supervisor copies `/work` out through the fd init sent it. It takes regular files only, up to 8 directories deep, with names that are valid UTF-8 without control characters, up to the file-count and byte caps. It creates each destination with `O_EXCL | O_NOFOLLOW`.
3. The supervisor closes the release pipe. init exits, and every tmpfs disappears with the namespace.

## The Sentry

seccomp alone can only allow or deny a call by number and simple arguments. It can't safely inspect a path, because a path is a pointer into memory that another thread can change after the check (a TOCTOU race). The Sentry (`sentry.rs`) borrows gVisor's answer: it doesn't check the call, it **performs it on the job's behalf**.

For each `openat`, `open` or `creat` notification, the supervisor:

1. reads the path string once from `/proc/<pid>/mem` (at most 4 KiB), then checks with `SECCOMP_IOCTL_NOTIF_ID_VALID` that the notification is still live. This ensures the pid wasn't recycled and the memory read came from the right process.
2. resolves relative paths against the job's cwd or dirfd (from `/proc/<pid>/cwd` or `/proc/<pid>/fd/N`), and translates `/proc/self` to the job's pid inside the namespace.
3. refuses writes anywhere under `/proc`.
4. opens the path itself with `openat2(root_of_job, path, flags, RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`. `RESOLVE_IN_ROOT` makes the kernel treat the job's root as `/` throughout resolution, `..` and absolute symlinks included, so no path string can reach outside the sandbox.
5. for a write, checks where the open actually landed: the file's `st_dev` must be one of the job's own tmpfs mounts (`/work`, `/tmp`, `/dev/shm`), or the file must be `/dev/null`. This handles symlinks such as `/var/tmp → /tmp`, `O_TMPFILE` and hard links, which path-prefix checks get wrong.
6. injects the resulting fd into the job with `SECCOMP_IOCTL_NOTIF_ADDFD` (the `SEND` flag), so the job's `open` returns it as if the job had opened it.

Refused opens return `EACCES` and are recorded in `denials`. `minibox -v` logs every emulated open.

The Sentry is an independent check on the filesystem: even if a bug let the job see a host path, its opens would still be resolved inside the job's root.

## Source map

| File | What's in it |
|---|---|
| `crates/sandbox/src/run.rs` | clone, supervisor event loop, init, job setup, copy-out. |
| `crates/sandbox/src/mounts.rs` | Opening host paths, building the root, `pivot_root`. |
| `crates/sandbox/src/privs.rs` | Capabilities, securebits, `no_new_privs`, rlimits. |
| `crates/sandbox/src/landlock.rs` | Landlock ruleset per ABI version. |
| `crates/sandbox/src/seccomp/table.rs` | Allow, deny and ioctl lists. |
| `crates/sandbox/src/seccomp/filter.rs` | BPF program generation. |
| `crates/sandbox/src/sentry.rs` | Open emulation. |
| `crates/sandbox/src/config.rs` | `Config` and `Limits`. |
| `crates/sandbox/src/report.rs` | The JSON report. |
| `crates/sandbox/src/main.rs` | The CLI. |
| `crates/service/src/api.rs` | HTTP routes and auth. |
| `crates/service/src/model.rs` | Request validation and job kinds. |
| `crates/service/src/store.rs` | `DATA_DIR` layout, uploads, sweep. |
| `crates/service/src/queue.rs` | The job queue on `DATA_DIR`: admission, claims, attempts, heartbeats, reaper. |
| `crates/service/src/fslock.rs` | Locks that work across threads, processes and hosts (`flock` plus an in-process mutex). |
| `crates/service/src/worker.rs` | Worker slots and chores. |
| `crates/service/src/sandbox.rs` | Building `minibox` arguments, parsing reports, layer check. |
| `crates/service/src/profiles.rs` | Runtime profiles: `PROFILES_FILE`, validation, pinning (uv.lock and dataset SHA-256), timeouts. |
| `crates/service/src/exec.rs` | The shared profile execution path (`boxd run` and workers): run directory, adapter files, `minibox` arguments, outcome, exact result. |
| `crates/service/src/cli_run.rs` | `boxd run`, the one-shot local command. |
| `runtime/launchers/python_main.py` | The python-main adapter's launcher: calls `main(params)`, writes `result.json`. |
| `runtime/sql_runner.py` | The DuckDB runner for `kind: sql`. |
