# Minibox review and implementation plan

Reviewed 13 December 2026 against the working tree, including the in-progress upload retention changes. This document describes proposed work. Minibox currently requires Redis in all service modes.

**Recommendation** — Make `boxd all` work out of the box with a bounded in-memory queue and filesystem recovery. Keep Redis optional for separate API and worker processes and multi-node deployments. Preserve the HTTP API and the existing sandbox boundary.

## Status (13 December 2026)

Every finding below is fixed, with regression tests:
- 92 tests in total. Runtime pytest 13; service 22 unit and 19 integration against real Redis; sandbox 38.
- `deploy/e2e.sh` passes.
- Clippy is clean.

| Finding | Fix | Tests |
|---|---|---|
| SQL input order | Inputs are passed to the runner in submission order. View names are validated case-insensitively at submit (`model.rs`) and in the runner; `data` is reserved for the first input. | `runtime/tests/test_sql_runner.py`, `sql_data_is_the_first_input_and_numbers_are_exact`, `sql_view_names_must_be_unambiguous` |
| Redis recovery | Enqueue, start, complete and reap are atomic Lua scripts. `complete` commits only for the current attempt token and acknowledges in the same step. `reap` re-checks the heartbeat and decides before exposing a job. Per-attempt result directories. | `reaper_never_replays_a_finished_job`, `reaper_never_exposes_an_exhausted_job_to_workers`, `a_superseded_attempt_cannot_overwrite_the_result` |
| Worker supervision | Supervised slots and chores (restart with backoff, panics caught). Retried start and commit. The heartbeat is its own task and outlives the slots during shutdown, a further bug found while fixing this. | `supervised_tasks_restart_after_errors_and_panics`, `backoff_is_bounded`, `failed_commits_are_retried`, `graceful_shutdown_keeps_the_heartbeat_until_jobs_finish` |
| Upload retention | Pins from admission to commit. Publish, pin and delete serialised by a striped `flock`. Refresh errors are returned. | `sweep_never_deletes_an_upload_a_job_was_accepted_with`, `sweep_never_deletes_a_file_that_was_just_uploaded_again` (200-round races), `pinned_uploads_never_expire`, `accepted_inputs_survive_a_long_queue_wait` |
| Job lifetime | Expiry refreshed at start and at completion. Scripts never recreate expired hashes. The job directory is touched at completion. | `job_retention_counts_from_completion` |
| Queue capacity | Bound checked inside the enqueue script. Refused jobs are cleaned up. | `queue_bound_holds_under_concurrent_submissions` |
| SQL result memory and decimals | Results are streamed to Parquet; the preview is bounded by rows and bytes. Exact decimals as strings, documented as a change in v0.2.1. | `runtime/tests/test_sql_runner.py` |

Still open:
- the standalone (no-Redis) queue design below, deferred;
- ~~repo-wide `cargo fmt`~~: done in its own commit, and CI now enforces `cargo fmt --check` and `cargo clippy -D warnings`.

## Review findings in priority order

The following are source review findings. The race conditions still need targeted regression tests. Preserve the existing working tree changes when implementing fixes.

| Priority | Finding and impact | Change and regression test |
|---|---|---|
| P0 | [SQL input order](../runtime/sql_runner.py#L49) — The runner sorts filenames. With `sales.parquet` then `customers.parquet`, `data` can silently query customers, contrary to the [API contract](api.md#L205). | Pass ordered input names from the job spec. Reserve `data` for the first input. Reject ambiguous aliases after normalisation and case folding in [validation](../crates/service/src/model.rs#L195). Test reverse alphabetical order with distinct row counts and colliding names such as `a-b` and `a_b`. |
| P0 | [Redis recovery](../crates/service/src/queue.rs#L154) — The reaper exposes a job to workers before checking attempts and updating status. [Completion and acknowledgement](../crates/service/src/worker.rs#L84) are separate. A crash can replay a completed job. | Atomically check ownership, status and retry budget before requeueing. Commit terminal status and remove the processing entry together. Test a competing claimant, a crash at completion, and an expired attempt returning late. |
| P0 | [Worker supervision](../crates/service/src/worker.rs#L58) — A failed acknowledgement can terminate a slot. The supervisor logs errors, ignores task panics and continues heartbeating even with zero slots. The [hourly sweep](../crates/service/src/worker.rs#L146) can also delay heartbeats beyond the 20-second lease. | Supervise every slot and handle panics. Restart with bounded backoff or exit for the process supervisor. Run heartbeats independently of slow cleanup. Test a failed acknowledgement, a slot panic and a sweep longer than the lease. |
| P1 | [Upload retention](../crates/service/src/store.rs#L99) — A sweep can delete a file after checking its old modification time while a concurrent submission or re-upload refreshes it. A duplicate upload can discard its temporary copy and ignore a failed refresh. | Coordinate deletion, refresh and publication per file across all processes sharing the store. Pin inputs from admission through terminal state. Handle refresh errors explicitly. Race expiry against re-upload and submission. Verify accepted inputs survive a long queue wait. |
| P1 | [Job lifetime](../crates/service/src/queue.rs#L81) — Redis expiry starts at enqueue. The pending list can retain a missing job and the [filesystem sweep](../crates/service/src/store.rs#L145) can delete active work. | Apply result retention from terminal completion. Define a separate optional queue age limit and document any change to `JOB_TTL_S`. Test short TTLs while queued, running and finished. Ensure cleanup never recreates expired hashes without a TTL. |
| P1 | [Queue capacity](../crates/service/src/api.rs#L102) — Checking depth before enqueue lets concurrent submissions exceed `MAX_QUEUE`. | Enforce the bound inside admission. Return HTTP 429 when full and clean up unaccepted job files. Race multiple submissions for one remaining slot. |
| P1 | [SQL result memory](../runtime/sql_runner.py#L65) — The runner materialises the full Arrow result for a 1,000-row preview. Fractional decimals also lose precision when converted to floats. | Stream batches to a Parquet writer, count rows and bound the preview by rows and bytes. Respect the API's 1 MiB JSON limit. Define an exact decimal representation with a documented compatibility plan. Test empty, wide, large and high-precision results. |

## Where Redis is used today

| Component | Responsibility |
|---|---|
| [Queue](../crates/service/src/queue.rs) | Pending and per-worker lists, status hashes, attempts, heartbeats, recovery, expiry and periodic task locks |
| [API](../crates/service/src/api.rs) | Queue depth, health checks, admission, job status and long polling |
| [Worker](../crates/service/src/worker.rs) | Claim, execute, record outcome, acknowledge and maintain worker liveness |
| [Startup](../crates/service/src/main.rs) and [settings](../crates/service/src/settings.rs) | Even in `all` mode the API and worker currently connect independently to Redis |
| [Compose](../deploy/docker-compose.yml), [Kubernetes](../deploy/k8s/minibox.yaml) and [KEDA](../deploy/k8s/keda.yaml) | Redis service, connection settings and scaling based on pending list length |
| [Service tests](../crates/service/tests/service.rs) and [test runner](../dev/test.sh) | Real Redis setup and direct Redis operations for recovery tests |

[Store](../crates/service/src/store.rs) already persists uploads, job specifications, code, reports and output files. The sandbox binary has no Redis dependency.

## Proposed queue design

### Operating modes

| Mode | Proposed selection | Deployment boundary |
|---|---|---|
| Standalone | `boxd all` with `QUEUE_BACKEND=memory` | One process owns one data directory. Multiple local worker slots share one queue. No Redis server or new queue crate. |
| Distributed | `boxd api`, `boxd worker` or `boxd all` with `QUEUE_BACKEND=redis` | Redis coordinates processes. Shared storage holds files. Existing KEDA scaling remains available. |

For compatibility, honour an explicit backend first. When unset, use Redis for split modes and existing installations that explicitly set `REDIS_URL`. Otherwise default `all` to memory. Detect whether the URL was supplied before applying its current localhost default. Reject split modes with memory, unknown backends and Redis requests on builds without Redis support. Never silently switch backends during an outage.

Make the existing Redis crate optional behind a `redis-backend` Cargo feature. Build distributed images and Redis tests with that feature explicitly. Document upgrade commands and require draining or migrating existing jobs before changing backends. Keep the standalone data directory exclusive to one owner and fail clearly on conflicting startup.

### Shared interface

1. Split `crates/service/src/queue.rs` into `queue/mod.rs`, `queue/memory.rs` and `queue/redis.rs`. A backend enum is sufficient. Keep Redis connections and commands private to the Redis implementation.
2. Expose typed operations for admission, claim, completion, lookup, depth and recovery. Return a claim containing the job ID and a unique attempt token. Replace generic field updates and separate acknowledgement with ownership-checked transitions.
3. Construct the backend once in [main.rs](../crates/service/src/main.rs). Inject the same handle into the API and worker in `all` mode. Two independent memory queues would strand submitted jobs.
4. Use a bounded FIFO `VecDeque`, a `HashMap` of typed job states and an `Arc` with a Tokio mutex. Use `Notify` with safe waiter registration or an equivalent wake-up mechanism. Keep disk I/O outside the global queue lock. Reserve capacity before asynchronous persistence and release reservations on failure or cancellation.
5. Keep `WORKER_SLOTS` as the execution bound. Preserve the default of one until aggregate memory use is measured. Stop claiming on shutdown, wake idle slots and finish active work. Local supervision replaces distributed heartbeats and reaping in memory mode.

### Restart recovery and result ownership

Pure memory loses pending work and status on restart. Use the existing filesystem for durability if accepted jobs must survive restarts.

- Add `jobs/<id>/status.json` containing a schema version, state, timestamps, attempts, current attempt token and the committed result location when complete. Preserve the existing job spec and code.
- Persist the spec, code and initial queued state before returning HTTP 202. Use temporary files on the same filesystem, atomic replacement and file and directory syncing for the durability promised. Treat incomplete submissions separately from accepted jobs.
- Persist the running attempt before launching the sandbox. Write reports and outputs to attempt-specific directories. Publish only the winning attempt by committing its result location. Both status and download handlers must use that committed location.
- Before accepting work on startup, restore queued jobs in submission order, rebuild upload references, reconcile interrupted attempts against committed outcomes and enforce `MAX_ATTEMPTS`. Restore unexpired terminal states. Report malformed records and avoid guessing whether legacy jobs should run again.
- Treat execution as **at least once**. A crash before durable completion can cause a retry. Reject stale completion tokens and never let a retry erase another attempt's published files.
- For Redis, use atomic server-side transitions such as Lua scripts for capacity checks, recovery and completion. Recheck the heartbeat and claim ownership during recovery. Keep blocking waits separate from the shared Redis connection and test reconnection after a Redis restart.

## Delivery and verification

1. Add regression tests for the P0 findings, fix SQL ordering and worker supervision, then establish the typed queue contract and Redis transition tests.
2. Implement standalone mode and recovery. Run the same queue contract tests against both backends. Verify a standalone build runs with Redis unavailable and excludes the Redis client dependency.
3. Test process termination after acceptance, during execution and after result publication. Verify completed jobs stay terminal, retries respect the limit, stale attempts cannot overwrite results and a second standalone owner is rejected.
4. Update the Dockerfile, Compose, Kubernetes, CI, test scripts, README and API, architecture and operations guides. Keep distributed end-to-end coverage and add a standalone smoke test covering upload, submission, polling, download and restart.
5. Run `dev/test.sh`, `deploy/e2e.sh`, `cargo fmt --all -- --check` and Linux Clippy checks. Record results for each backend and separate unrelated formatting changes.

**Review baseline** — All 63 tests passed under `dev/test.sh` on Linux in Docker. `git diff --check` passed. Rust formatting checks reported differences. The separate Compose end-to-end suite was not run. The passing suite does not establish the proposed recovery guarantees.

## Follow-up work

- **Operations** — Separate liveness from readiness. Track queue age, active slots, retries, execution latency and cleanup failures. Measure startup scan time before introducing an expiration index or embedded database.
- **API** — Add idempotency keys for client retries, cancellation, structured errors and explicit truncation metadata.
- **Deployment** — Evaluate per-job resource accounting, tenant ownership and quotas, audit history, load testing and an independent security assessment before public multi-tenant use.
- **LLM integration** — Add schema discovery, input provenance, exact numerical results and verification of numerical claims against returned data. Consider an MCP adapter after the API contract stabilises.
