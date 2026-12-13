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
- **Redis** with append-only persistence, so queued jobs survive a Redis restart.
- **One shared `data` volume** mounted at `/data` in the API and every worker.
- **API container:** read-only root, all capabilities dropped, `no-new-privileges`.
- **Worker containers:**
  - read-only root, all capabilities dropped, `no-new-privileges`;
  - `seccomp=./worker-seccomp.json`, which allows exactly what workers and their sandboxes need;
  - `apparmor=unconfined`, because Docker's default AppArmor profile forbids `mount()` even inside a user namespace.

  They have their own memory, CPU and pid limits.
- **`stop_grace_period: 5m`,** so running jobs can finish when you scale down.

To use a NAS share, mount it read-only into the workers and set `SHARE_ROOT`. There's a commented example in the compose file.

`deploy/e2e.sh` brings up this exact deployment, runs 50 jobs on 3 workers, and kills a worker mid-job.

## Kubernetes

`deploy/k8s/minibox.yaml` contains:
- a namespace, Secret and ConfigMap;
- a ReadWriteMany PVC;
- Redis;
- the API Deployment and Service;
- the worker Deployment;
- a NetworkPolicy that lets workers reach only Redis and DNS.

`deploy/k8s/keda.yaml` scales workers on queue length.

Before you apply them:

1. **Image:** build and push `deploy/Dockerfile --target runtime`, then replace `registry.example.com/minibox:latest`.
2. **Storage:** set `storageClassName` to a ReadWriteMany class (NFS, EFS, Filestore, CephFS…).
3. **Seccomp profile:** install `deploy/worker-seccomp.json` on every node as `/var/lib/kubelet/seccomp/minibox-worker.json`, using a DaemonSet or the Security Profiles Operator.
4. **Nodes:** make sure they meet the [host requirements](#host-requirements). Workers on a node that doesn't will log the missing layer and exit.
5. **Secrets:** replace the API keys in the Secret, and use a managed Redis with auth and TLS in production.

**Stronger isolation:** run workers under a microVM runtime by uncommenting `runtimeClassName: kata`. Each worker pod then has its own kernel, so even a kernel exploit only reaches a throwaway VM. gVisor as the pod runtime doesn't currently provide Landlock or seccomp user notification, so workers would refuse to start on it unless you relax `REQUIRED_LAYERS`.

## Sizing

- **Keep `WORKER_SLOTS=1`.** The worker container's memory and CPU limits then *are* the job's limits, and an out-of-memory job only kills itself: the sandbox has `oom_score_adj=1000`. With several slots, jobs in one container share its memory.
- **Memory per worker:** the most a single job needs, plus about 100 MiB for the worker. Remember that `/work` and `/tmp` are tmpfs, so data written there counts against memory too.
- **Number of workers:** expected concurrent jobs. Each job is a fresh sandbox, and sandbox start-up costs about 2 ms, so throughput depends on the jobs themselves. Polars and DuckDB jobs over a 1M-row file take about 0.3 s each.
- **Scaling on queue depth:** KEDA's Redis list trigger on `<prefix>:q:pending`, or anything that reads `queued` from `/healthz`.
- **API replicas:** 2+ for availability. The API does little work apart from streaming uploads.

## Storage

`DATA_DIR` layout:

```
DATA_DIR/
  files/<sha256>.parquet     uploaded inputs (content-addressed); mtime = last use
  pins/<sha256>/<job-id>     unfinished jobs using an upload: it can't be deleted
  locks/<xx>.lock            flock()s serialising upload publish / pin / delete
  tmp/                       uploads in progress
  jobs/<job-id>/
    spec.json                validated job
    job/main.py | query.sql | script.sh
    runs/<attempt>/          one directory per attempt; the committed one is the result
      report.json            minibox's report
      out/                   files the job left in /work
```

**Locks need `flock` support:**
- Publishing an upload, pinning it for a job and deleting it each take an advisory `flock` on `locks/<xx>.lock`, so the sweep can never delete a file that a job was just accepted with or that was just uploaded again.
- This works across all processes on a host. If `DATA_DIR` is a network filesystem shared by several hosts, it must support `flock`. NFSv4 and most cloud file services (EFS, Filestore, Azure Files NFS) do; NFSv3 without `lockd` doesn't.

An hourly sweep, run by one worker at a time, deletes expired data:
- **Job directories** older than `JOB_TTL_S` (default 7 days) **since the job finished**, and stale temporary uploads. The Redis job hashes expire at the same time. A job still queued after `JOB_TTL_S` expires without running.
- **Uploads not used for `UPLOAD_TTL_DAYS`** (default 7). "Used" means uploaded again, or read by a submitted or running job: each use resets the file's modification time, which is its clock. A file people keep querying is never deleted; one nobody has touched for N days is. Set `UPLOAD_TTL_DAYS=0` to keep uploads forever.
- **Never an upload pinned by an unfinished job,** however long it has waited. Pins are released when the job's outcome is committed; pins of jobs whose directory no longer exists are ignored.

Deletion happens within about an hour of the deadline. After an upload is deleted, jobs naming it are refused with `400 unknown file_id`. Clients can upload the file again, which gives back the same `file_id`.

## Security checklist

- [ ] `API_KEYS` set to long random values. Without it the API is open; it logs a warning at start-up.
- [ ] The API is behind TLS (an ingress or load balancer). `boxd` itself serves plain HTTP.
- [ ] Redis is reachable only by the API and workers (NetworkPolicy, firewall), or uses auth and TLS.
- [ ] Workers run with the generated seccomp profile, not `seccomp=unconfined`.
- [ ] `REQUIRED_LAYERS` left at its default (`namespaces,landlock,seccomp,sentry`).
- [ ] Workers have no cloud credentials and no service-account token (`automountServiceAccountToken: false`), and nothing mounted except `DATA_DIR`, `/tmp` and the optional read-only share.
- [ ] `SHARE_ROOT`, if used, is mounted **read-only** and contains only data the API's callers may read.
- [ ] Job results are treated as untrusted data by whatever consumes them, especially LLMs.
- [ ] For hostile multi-tenant use: workers in a Kata/Firecracker runtime class, on dedicated nodes.

## Monitoring

- **Health:** `GET /healthz` returns `{"ok":true,"queued":N}`, or `503` if Redis is down. Use it for readiness probes and for alerting on a growing queue.
- **Logs:** `RUST_LOG=info` (or `debug`). Workers log start-up layer checks, each job's outcome, requeues by the reaper, and sweeps (`expired job data and unused uploads deleted`).
- **Worker liveness:**
  - `SMEMBERS mb:workers` lists every worker id seen;
  - `EXISTS mb:worker:<id>` shows whether that worker is alive;
  - `LRANGE mb:q:proc:<id> 0 -1` shows what it's running.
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

## Upgrading

- **Workers drain gracefully:** on `SIGTERM` they stop claiming jobs, finish the ones they're running (within the grace period) and keep heartbeating until they're done. Jobs killed harder than that are re-queued by the reaper, so rolling restarts lose no work.
- **Upgrading to v0.2.1** (per-attempt result directories and atomic queue scripts): upgrade the **API first**, then the workers. The new API still reads results that old workers wrote in the old layout, but the old API can't find results that new workers write. Jobs submitted before the upgrade run normally.
- **Allow-list changes:** if you change the seccomp allow-list, regenerate `deploy/worker-seccomp.json` (`minibox docker-seccomp`) and roll it out to nodes **before** the new image.
