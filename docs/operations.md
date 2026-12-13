# Operations guide

How to deploy, size, monitor and troubleshoot minibox.

## Contents

- [Host requirements](#host-requirements)
- [Docker Compose](#docker-compose)
- [Kubernetes](#kubernetes)
- [Sizing](#sizing)
- [Storage](#storage)
- [Security checklist](#security-checklist)
- [Monitoring](#monitoring)
- [Troubleshooting](#troubleshooting)
- [Runtime profiles](#runtime-profiles)
- [Upgrading](#upgrading)

---

## Host requirements

Workers need a Linux kernel that supports every layer in `REQUIRED_LAYERS`:

| Need | Why | Check |
|---|---|---|
| Linux 5.14+, x86_64 or arm64 | `openat2`, seccomp user notification with ADDFD, `close_range`. | `uname -r` |
| Unprivileged user namespaces | The sandbox runs without root. | `sysctl user.max_user_namespaces` must be > 0. |
| Ubuntu 23.10+ only: `kernel.apparmor_restrict_unprivileged_userns=0` | Ubuntu blocks unprivileged user namespaces by default. | `sysctl kernel.apparmor_restrict_unprivileged_userns` |
| Landlock in the active LSM list | File and network rules. ABI 4+ adds TCP rules; ABI 6+ adds signal scoping. | `cat /sys/kernel/security/lsm` must include `landlock`. |

The quickest check is to run `minibox check` on the host or in the worker container:

```
kernel landlock ABI: 8
{"namespaces":true,"landlock_abi":8,"seccomp":true,"sentry":true,"proc":false}
ok: all layers active
```

The API has no special requirements.

Tested so far on:
- Docker Desktop (arm64, kernel 7.0);
- GitHub Actions `ubuntu-24.04` (x86_64) and `ubuntu-24.04-arm`, with the AppArmor sysctl above.

## Docker Compose

```bash
export API_KEYS="$(openssl rand -hex 24)"
docker compose -f deploy/docker-compose.yml up -d --build --scale worker=4
curl localhost:8080/healthz
```

What the compose file sets up:
- **One shared `data` volume** mounted at `/data` in the API and every worker. It holds uploads, results and the job queue; there is no other component.
- **API container:** read-only root, all capabilities dropped, `no-new-privileges`.
- **Worker containers:**
  - read-only root, all capabilities dropped, `no-new-privileges`;
  - `seccomp=./worker-seccomp.json`, which allows exactly what workers and their sandboxes need;
  - `apparmor=unconfined`, because Docker's default AppArmor profile forbids `mount()` even inside a user namespace.

  They have their own memory, CPU and pid limits.
- **`stop_grace_period: 5m`,** so running jobs can finish when you scale down.

To use a NAS share, mount it read-only into the workers and set `SHARE_ROOT`. There's a commented example in the compose file.

`deploy/e2e.sh` brings up this exact deployment, runs 50 jobs on 3 workers, and kills a worker mid-job.

To put the data volume on NFS, as a multi-host deployment would, add `-f deploy/docker-compose.nfs.yml` and set `NFS_SERVER` and `NFS_EXPORT`. `deploy/e2e.sh` does this when `NFS_SERVER` is set, and CI runs it against a real NFSv4 server.

## Kubernetes

`deploy/k8s/minibox.yaml` contains:
- a namespace, Secret and ConfigMap;
- a ReadWriteMany PVC (uploads, results and the queue);
- the API Deployment and Service;
- the worker Deployment;
- a NetworkPolicy that gives workers no network at all: they only use the shared volume, which the node mounts.

`deploy/k8s/keda.yaml` scales workers on queue length (KEDA, or the Custom Metrics Autoscaler on OpenShift). It reads `queued` from the API's `/healthz`.

Before you apply them:

1. **Image:** build and push `deploy/Dockerfile --target runtime`, then replace `registry.example.com/minibox:latest`.
2. **Storage:** set `storageClassName` to a ReadWriteMany class with working `flock` and atomic rename: NFSv4, EFS, Filestore, CephFS, Azure Files NFS… (see [Storage](#storage)).
3. **Seccomp profile:** install `deploy/worker-seccomp.json` on every node as `/var/lib/kubelet/seccomp/minibox-worker.json`, using a DaemonSet or the Security Profiles Operator.
4. **Nodes:** make sure they meet the [host requirements](#host-requirements). Workers on a node that doesn't will log the missing layer and exit.
5. **Secrets:** replace the API keys in the Secret.

**Stronger isolation:** run workers under a microVM runtime by uncommenting `runtimeClassName: kata`. Each worker pod then has its own kernel, so even a kernel exploit only reaches a throwaway VM. gVisor as the pod runtime doesn't currently provide Landlock or seccomp user notification, so workers would refuse to start on it unless you relax `REQUIRED_LAYERS`.

## Sizing

- **Keep `WORKER_SLOTS=1`.** The worker container's memory and CPU limits then *are* the job's limits, and an out-of-memory job only kills itself: the sandbox has `oom_score_adj=1000`. With several slots, jobs in one container share its memory.
- **Memory per worker:** the most a single job needs, plus about 100 MiB for the worker. Remember that `/work` and `/tmp` are tmpfs, so data written there counts against memory too.
- **Number of workers:** expected concurrent jobs. Each job is a fresh sandbox, and sandbox start-up costs about 2 ms, so throughput depends on the jobs themselves. Polars and DuckDB jobs over a 1M-row file take about 0.3 s each.
- **Scaling on queue depth:** KEDA's `metrics-api` trigger (`deploy/k8s/keda.yaml`), or anything that reads `queued` from `/healthz`. A fixed number of workers works too.
- **API replicas:** 2+ for availability. The API does little work apart from streaming uploads.

## Storage

`DATA_DIR` layout:

```
DATA_DIR/
  files/<sha256>.parquet     uploaded Parquet inputs (content-addressed); mtime = last use
  files/<sha256>.data        other uploads (v2: CSV, JSON, ...), same rules
  cache/datasets/            profile dataset hashes (path, size, mtime, inode)
  pins/<sha256>/<job-id>     unfinished jobs using an upload: it can't be deleted
  locks/<xx>.lock            flock()s serialising upload publish / pin / delete
  tmp/                       uploads in progress
  queue/
    pending/<nanos>-<job-id>     jobs waiting for a worker
    claimed/<worker>/<…>         jobs a worker is running
    workers/<worker>             heartbeats
    queue.lock, chores.lock      admission and chore locks
  jobs/<job-id>/
    spec.json                validated job
    status.json              status, attempts, timestamps (the queue's record of the job)
    job/main.py | query.sql | script.sh
    runs/<attempt>/          one directory per attempt; the committed one is the result
      report.json            minibox's report
      out/                   files the job left in /work
```

**What the storage must provide.** The queue and the upload locks rely on:
- **Atomic `rename`**, so exactly one worker claims each job;
- **Working `flock`** across every process and host that mounts `DATA_DIR`: queue admission, each job's status changes, and upload publish / pin / delete take one.

Local disks, Docker volumes, **NFSv4**, CephFS (OpenShift Data Foundation), EFS, Filestore and Azure Files NFS provide both. **NFSv3 works only with `lockd`** (NLM) running; without it, `flock` silently isn't shared between hosts. SMB/CIFS and object-storage FUSE mounts (s3fs and similar) are not supported.

On NFS, keep the default mount options (`hard`; attribute caching on). minibox opens files before reading their times, which makes the client revalidate, and claims by rename, which the server decides. So cached directory listings can only delay a claim, never duplicate one. `deploy/e2e.sh` runs the full test over NFSv4 in CI.

An hourly sweep, run by one worker at a time, deletes expired data:
- **Job directories** (including their `status.json`) older than `JOB_TTL_S` (default 7 days) **since the job finished**, and stale temporary uploads. A job still queued after `JOB_TTL_S` expires without running, and its leftover queue entry is removed.
- **Uploads not used for `UPLOAD_TTL_DAYS`** (default 7). "Used" means uploaded again, or read by a submitted or running job: each use resets the file's modification time, which is its clock. A file people keep querying is never deleted; one nobody has touched for N days is. Set `UPLOAD_TTL_DAYS=0` to keep uploads forever.
- **Never an upload pinned by an unfinished job,** however long it has waited. Pins are released when the job's outcome is committed; pins of jobs whose directory no longer exists are ignored.

Deletion happens within about an hour of the deadline. After an upload is deleted, jobs naming it are refused with `400 unknown file_id`. Clients can upload the file again, which gives back the same `file_id`.

## Security checklist

- [ ] `API_KEYS` set to long random values. Without it the API is open; it logs a warning at start-up.
- [ ] The API is behind TLS (an ingress or load balancer). `boxd` itself serves plain HTTP.
- [ ] `DATA_DIR` is mounted only into the API and workers. Anyone who can write to it can queue jobs and change results.
- [ ] Workers have no network access (the NetworkPolicy in `deploy/k8s/minibox.yaml`).
- [ ] Workers run with the generated seccomp profile, not `seccomp=unconfined`.
- [ ] `REQUIRED_LAYERS` left at its default (`namespaces,landlock,seccomp,sentry`).
- [ ] Workers have no cloud credentials and no service-account token (`automountServiceAccountToken: false`), and nothing mounted except `DATA_DIR`, `/tmp` and the optional read-only share.
- [ ] `SHARE_ROOT`, if used, is mounted **read-only** and contains only data the API's callers may read.
- [ ] Job results are treated as untrusted data by whatever consumes them, especially LLMs.
- [ ] For hostile multi-tenant use: workers in a Kata/Firecracker runtime class, on dedicated nodes.

## Monitoring

- **Health:** `GET /healthz` returns `{"ok":true,"queued":N}`, or `503` if the queue in `DATA_DIR` can't be read (storage unavailable). Use it for readiness probes and for alerting on a growing queue.
- **Logs:** `RUST_LOG=info` (or `debug`). Workers log start-up layer checks, each job's outcome, requeues by the reaper, and sweeps (`expired job data and unused uploads deleted`).
- **Worker liveness**, from any pod that mounts `DATA_DIR`:
  - `ls -l --time-style=+%T $DATA_DIR/queue/workers` lists workers and their last heartbeat (every 5 s; older than 20 s means dead);
  - `ls $DATA_DIR/queue/claimed/<worker>` shows the jobs it's running;
  - `ls $DATA_DIR/queue/pending | wc -l` is the queue depth;
  - `cat $DATA_DIR/jobs/<id>/status.json` shows a job's status.
- **Things to alert on:**
  - queue depth rising for minutes;
  - jobs with `attempts > 1` (workers crashing);
  - `error` statuses;
  - workers exiting at start-up (a node missing a layer).

## Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| Worker exits with `required sandbox layer … is not available here` | The node lacks Landlock or user namespaces, or blocks them. | See [host requirements](#host-requirements). Run `minibox check` on that node. |
| `clone: Operation not permitted` or `EPERM` writing `uid_map` | Unprivileged user namespaces are disabled (Ubuntu's AppArmor sysctl, or `user.max_user_namespaces=0`). | Set the sysctls in the table above. |
| `mount: Permission denied` in a container | Docker's AppArmor or seccomp profile. | Run workers with `apparmor=unconfined` and `seccomp=worker-seccomp.json`. |
| `proc: false` in the layers | Mounting `/proc` isn't allowed in this container. | Expected, and the safer default. The job only needs `/proc` if you pass `--proc`. |
| Job `error` naming an input path, with "No such file or directory" | The API and worker don't share `DATA_DIR`. | Check both mount the same volume. |
| `400 … would both be the SQL view …` or `… reserved for the first input` | Two SQL inputs map to the same DuckDB view, or a later input is named `data`. | Give the inputs distinct `name`s. |
| Logs show `attempt superseded; outcome discarded` | A worker missed heartbeats (overloaded or paused), its job was re-queued, and another attempt now owns it. | Harmless: only one attempt's outcome is kept. If frequent, the worker is starved of CPU. |
| `400 unknown file_id` for a file uploaded earlier | It wasn't used for `UPLOAD_TTL_DAYS` and was deleted. | Upload it again (same bytes, same `file_id`), or raise `UPLOAD_TTL_DAYS`. |
| Job `failed`, `stderr` shows `ENOSYS` / "Function not implemented" | The code needs a syscall that isn't on the allow-list. | See [CONTRIBUTING.md](../CONTRIBUTING.md#extending-the-syscall-allow-list). |
| Job `failed` with `EACCES` and entries in `denials` | The code tried to open something outside the sandbox, or to write outside `/work` and `/tmp`. | Usually expected. Have the code write to `/work`. |
| Job `timeout` | The code was too slow for `timeout_s`. | Raise `timeout_s` (up to `MAX_TIMEOUT_S`), or ask for more efficient code. |
| `429` from submit | The queue is full (`MAX_QUEUE`). | Add workers, or raise `MAX_QUEUE`. |
| `/healthz` returns `503 queue: …` | `DATA_DIR` is unavailable or not writable on that pod. | Check the volume mount and its permissions (uid 1000 must be able to write). |
| A job is claimed twice, or the queue bound is exceeded, on shared storage | The storage doesn't really share `flock` between hosts (NFSv3 without `lockd`, some FUSE file systems). | Use NFSv4 or another storage from the [list above](#storage). |

## Runtime profiles

Profiles (v2 jobs and `boxd run`) are deployment data, not part of the image. To set them up:
1. **Build each version** with `deploy/build-profile.sh` ([profiles.md](profiles.md#building-a-profile-version)), on a host that can run sandboxes or offline with `OFFLINE=1`.
2. **Mount read-only into the API and every worker:**
   - `PROFILES_FILE` (default `/etc/minibox/profiles.toml`);
   - the environments (e.g. `/opt/minibox-profiles`);
   - the snapshots (e.g. `/srv/minibox-snapshots`).

   On Kubernetes or OpenShift, use a ConfigMap for the file and read-only volumes for the rest (commented in `deploy/k8s/minibox.yaml` and `deploy/docker-compose.yml`).
3. **Restart** the API and the workers after changing the file. A start-up with an invalid file fails, naming the profile.
4. **Publish a new snapshot or version** by adding a new directory and pointing the profile at it. Never change files in place: jobs already queued with the old ones end with `dataset snapshot unavailable` or `profile revision unavailable` instead of silently using new data.
5. **Grant restricted profiles** to named keys: `API_KEYS=batch:<secret>,…` and `allowed_keys = ["batch"]`.

`deploy/Dockerfile` has a `runtime-demo` target: the runtime image plus the demo profiles (quant-demo and tables-demo), which `deploy/e2e.sh` uses.

## Upgrading

- **Workers drain gracefully:** on `SIGTERM` they stop claiming jobs, finish the ones they're running (within the grace period) and keep heartbeating until they're done. Jobs killed harder than that are re-queued by the reaper, so rolling restarts lose no work.
- **Upgrading from v0.2 to v0.3** (Redis removed; the queue moves into `DATA_DIR`): old and new versions can't share a queue, so drain first.
  1. Stop sending new jobs (or scale the old API to zero).
  2. Wait until the old queue is empty and running jobs have finished.
  3. Stop the old workers, deploy v0.3 (API and workers), then remove Redis and its settings (`REDIS_URL`, `REDIS_PREFIX`).

  Uploads carry over. Status and results of jobs that finished before the upgrade aren't served by v0.3, because their status lived in Redis; their files stay in `DATA_DIR` until the sweep removes them.
- **Upgrading from v0.3 to v0.4** (profiles and the v2 API): no migration is needed. v1 routes, jobs, uploads and results are unchanged, except that `result` now keeps the exact digits `result.json` contains (it used to be re-encoded through floats). Two things to check:
  - **API keys containing `:`.** An `API_KEYS` entry whose part before the first `:` is a plain name (`letters digits - _ .`) is now read as `name:secret`. Check for existing keys of that form.
  - **Mixed versions.** Old workers can't run v2 jobs, so roll out the workers before the API.
- **Allow-list changes:** if you change the seccomp allow-list, regenerate `deploy/worker-seccomp.json` (`minibox docker-seccomp`) and roll it out to nodes **before** the new image.
