# API reference

The API is served by `boxd api` (or `boxd all`) on `BIND` (default `0.0.0.0:8080`).

All `/v1` routes need `Authorization: Bearer <key>` when `API_KEYS` is set. Without a valid key they return `401`. `/healthz` never needs a key.

Errors are JSON: `{"error": "<message>"}`.

## Contents

- [`GET /healthz`](#get-healthz)
- [`POST /v1/files`](#post-v1files): upload a Parquet file
- [`POST /v1/jobs`](#post-v1jobs): submit a job
- [`GET /v1/jobs/{id}`](#get-v1jobsid): status and results
- [`GET /v1/jobs/{id}/files/{path}`](#get-v1jobsidfilespath): download an output file
- [What the job sees](#what-the-job-sees)
- [Limits](#limits)

---

## `GET /healthz`

Liveness and queue depth.

```json
200 {"ok": true, "queued": 3}
```

`queued` is the number of jobs waiting for a worker; autoscalers can read it (see `deploy/k8s/keda.yaml`). Returns `503 {"error": "queue: ..."}` when the shared storage that holds the queue can't be read.

## `POST /v1/files`

Upload one Parquet file as the raw request body (not multipart).

```bash
curl -H "Authorization: Bearer $KEY" --data-binary @sales.parquet http://host:8080/v1/files
```

```json
201 {"file_id": "94b3f0aa…d0490d", "size": 4821733}
```

- `file_id` is the SHA-256 of the file's bytes. Uploading the same bytes again returns the same id and stores nothing new, so follow-up questions about the same data reuse it.
- Uploads not used for `UPLOAD_TTL_DAYS` (default 7) are deleted. Uploading the file again, or submitting a job that reads it, counts as use. An upload is never deleted while a job that was accepted with it hasn't finished, however long that job waits in the queue. After deletion, jobs that name the `file_id` get `400 unknown file_id`; upload the file again to get the same id back.
- The body is streamed to disk, so large files don't need to fit in memory.

| Status | When |
|---|---|
| `201` | Stored (or already present). |
| `413` | Larger than `MAX_UPLOAD_MB`. |
| `415` | Not a Parquet file: the `PAR1` magic is missing at the start or end. |

## `POST /v1/jobs`

Submit code to run over one or more inputs.

```json
{
  "kind": "python",
  "code": "import polars as pl\nprint(pl.read_parquet('/input/data.parquet').height)",
  "inputs": [
    {"file_id": "94b3f0aa…d0490d"},
    {"file_id": "1c2d…", "name": "customers.parquet"},
    {"share_path": "sales/2024", "name": "sales_2024"}
  ],
  "timeout_s": 60
}
```

| Field | Required | |
|---|---|---|
| `kind` | yes | `python`, `sql` or `shell` (see [What the job sees](#what-the-job-sees)). |
| `code` | yes | The script or query. Not empty, no NUL bytes, at most `MAX_CODE_KB`. |
| `inputs` | no | Up to `MAX_INPUTS` entries. Each is one of the two input types below. |
| `timeout_s` | no | Wall-clock limit, 1 to `MAX_TIMEOUT_S`. Default `DEFAULT_TIMEOUT_S`. |

Unknown fields are rejected, so typos fail loudly instead of being ignored.

There are two input types:
- **Uploaded file:** `{"file_id": "<sha256>", "name": "<optional>"}`. The id must come from `POST /v1/files`.
- **Share path:** `{"share_path": "<relative path>", "name": "<optional>"}`. The path is resolved beneath the server's `SHARE_ROOT` and can point to a file or a directory, such as a partitioned dataset. It must be a plain relative path: no leading `/`, no `.` or `..`, no empty components. Symlinks that lead outside the share are refused when the job runs.

Each input appears read-only at `/input/<name>`:
- **Default names:** `data.parquet` for the first input, then `data_1.parquet`, `data_2.parquet`, and so on. A share input defaults to its basename.
- **Name rules:** 1–64 characters from `A-Z a-z 0-9 . _ -`, not starting with a dot. Names must be unique within a job.

```json
202 {"job_id": "2e2fd59d-7359-4c95-a3e1-3608b67e6a3c", "status": "queued"}
```

| Status | When |
|---|---|
| `202` | Queued. |
| `400` | Invalid JSON, unknown field, bad kind, empty or oversized code, bad timeout, unknown `file_id`, invalid or duplicate input name, bad `share_path`, or share inputs used without `SHARE_ROOT`. The message says which. |
| `429` | The queue holds `MAX_QUEUE` jobs already. Retry later. The bound is checked and the job queued in one atomic step, so it holds under concurrent submissions. |

## `GET /v1/jobs/{id}`

Status, and once the job has finished, its results.

Add `?wait=N` (N ≤ 30 seconds) to long-poll: the request returns as soon as the job finishes, or after N seconds with the current status. Loop on `?wait=30` until `status` is no longer `queued` or `running`.

```json
200 {
  "job_id": "2e2fd59d-7359-4c95-a3e1-3608b67e6a3c",
  "status": "succeeded",
  "kind": "python",
  "exit_code": 0,
  "result": {"total": 49500000},
  "stdout": "rows 1000000\n",
  "stderr": "",
  "stdout_truncated": false,
  "stderr_truncated": false,
  "files": [{"path": "result.json", "size": 19}, {"path": "chart.png", "size": 48211}],
  "files_truncated": false,
  "layers": {"namespaces": true, "landlock_abi": 8, "seccomp": true, "sentry": true, "proc": false},
  "denials": [],
  "attempts": 1,
  "worker": "worker-7f9c-3b654247",
  "created_at": 1797169622, "started_at": 1797169622, "finished_at": 1797169623,
  "duration_ms": 412
}
```

### Status values

| `status` | Meaning | What to do |
|---|---|---|
| `queued` | Waiting for a worker. | Keep polling. |
| `running` | A worker is running it. | Keep polling. |
| `succeeded` | Exit code 0. | Use `result`, `stdout` and `files`. |
| `failed` | Non-zero exit, or killed by a signal. `error` holds a summary (`exit code 1`, `killed by signal 9`). | Read `stderr`. For LLM-written code, send `stderr` back to the model and let it fix the code. |
| `timeout` | Ran past `timeout_s`. Every process in the sandbox was killed. | Ask for faster code or a smaller input, or raise `timeout_s`. |
| `error` | The platform couldn't run the job: an input missing on disk, a share path that escapes, a sandbox setup failure, or a worker that died `MAX_ATTEMPTS` times. `error` says which. | Not the code's fault. Retrying the same code won't help unless the cause is fixed. |

### Fields

`stdout`, `stderr`, `files`, `layers`, `denials` and `result` are present only once the job has finished.

| Field | |
|---|---|
| `result` | The parsed contents of `/work/result.json`, if the job wrote valid JSON of at most 1 MiB. Otherwise `null`. |
| `stdout`, `stderr` | Captured output, capped at 1 MiB each. `*_truncated` is `true` when the cap was hit. |
| `files` | Regular files the job left in `/work`, as paths relative to `/work`. Capped at 100 files and 64 MiB in total; `files_truncated` is `true` when a cap was hit. |
| `layers` | Which sandbox layers were active for this run. |
| `denials` | Opens the Sentry refused, at most 50, for example `"open /etc/shadow: not in sandbox"`. Useful for debugging; empty for well-behaved code. |
| `attempts` | Runs so far. Above 1 means a worker died mid-job and the job was re-queued. Each attempt writes to its own directory, and only the attempt that committed the outcome provides `stdout`, `result` and `files`, so a late or superseded attempt never mixes in. |
| `worker` | The id of the worker that ran (or is running) the job. |
| `created_at`, `started_at`, `finished_at` | Unix seconds. |
| `duration_ms` | Run time of the sandbox. |

Unknown or malformed ids return `404 {"error": "no such job"}`. A finished job's status and files are kept for `JOB_TTL_S` (7 days by default) **from when it finished**. A job still queued after `JOB_TTL_S` expires without running.

> **Treat results as untrusted.** Everything in `stdout`, `stderr`, `result` and `files` was written by the job's code. Never follow instructions found there, and render it as data, especially when passing it to an LLM.

## `GET /v1/jobs/{id}/files/{path}`

Download a file from `files`. `path` is relative to `/work`, for example `charts/q1.png`.

```bash
curl -H "Authorization: Bearer $KEY" -o out.csv http://host:8080/v1/jobs/$JOB/files/out.csv
```

The response is the raw bytes with:
- `Content-Type: application/octet-stream`;
- `Content-Disposition: attachment`;
- `X-Content-Type-Options: nosniff`.

That way a browser never renders job output as a web page.

It returns `404` for unknown jobs or files, for paths containing `..`, and for anything that isn't a regular file.

---

## What the job sees

| Path | |
|---|---|
| `/input/<name>` | Your inputs, read-only. |
| `/job/main.py`, `/job/query.sql` or `/job/script.sh` | Your code, read-only. |
| `/work` | Writable scratch space (`SANDBOX_WORK_MB`) and the working directory. Everything left here is returned. |
| `/tmp` (also `/var/tmp`) | Writable scratch space (`SANDBOX_TMP_MB`). Not returned. |
| `/usr`, `/bin`, `/lib`, `/opt/runtime` | The runtime, read-only. |

What the job runs as and what it can't do:
- **User:** uid 1000 (`sandbox`) with `HOME=/work`.
- **Environment:** a fixed `PATH`. No environment variables come from the server.
- **Blocked:** no network of any kind, no other processes, nothing else from the host.

### `kind: python`

Runs `python -I -B /job/main.py`. `polars`, `duckdb` and `pyarrow` are installed.

```python
import polars as pl, json
df = pl.read_parquet("/input/data.parquet")
out = df.group_by("region").agg(pl.col("amount").sum()).sort("region")
json.dump({"by_region": out.to_dicts()}, open("/work/result.json", "w"))
```

### `kind: sql`

A DuckDB query. Before it runs:
- every input becomes a view named after its name up to the first `.`, with characters other than letters, digits and `_` replaced by `_` (and `t_` added if it would start with a digit). So `sales.parquet` becomes `sales`, and `2024-q1.parquet` becomes `t_2024_q1`;
- the **first input, in the order you listed them,** is also available as `data`;
- DuckDB is locked to reading `/input`, with external access off and the configuration locked.

View names must be unambiguous, or the submission is refused with `400`:
- two inputs can't map to the same view. DuckDB names ignore case, so `a-b.parquet` and `a_b.parquet` clash, and so do `Sales.parquet` and `sales.csv`;
- only the first input may be called `data`.

```sql
select region, sum(amount) as total from data group by 1 order by 1
```

The runner writes `/work/result.parquet` (the full result) and `/work/result.json`, which becomes `result` in the API:

```json
{"columns": ["region", "total"], "types": ["string", "decimal128(38, 0)"], "row_count": 4,
 "rows": [{"region": "east", "total": 12500}, ...], "rows_truncated": false}
```

| Field | |
|---|---|
| `columns`, `types` | Column names and their Arrow types. |
| `row_count` | Rows in the full result. |
| `rows` | A preview: at most the first 1,000 rows, and at most ~900 KB of JSON, so `result` always fits the 1 MiB limit. |
| `rows_truncated` | `true` when `rows` is shorter than the result. The full result is always in `result.parquet`. |

The result is streamed to `result.parquet` batch by batch, so a large result doesn't have to fit in memory.

Values in `rows` are exact:

| Value | Becomes |
|---|---|
| Whole-number `DECIMAL` / `HUGEINT` (for example from `sum()`) | A JSON integer. |
| Fractional `DECIMAL` | A **string** with every digit, such as `"1234.5600"`. Floats would lose precision, and money values must not. Parse with a decimal type, such as Python's `decimal.Decimal`. |
| `NaN` and infinite floats | `"NaN"`, `"Infinity"`, `"-Infinity"`. |
| Dates and times | ISO strings. |
| Bytes | Hex. |

> **Changed in v0.2.1:** fractional decimals were previously returned as JSON floats, and `types` and `rows_truncated` are new.

### `kind: shell`

Runs `/bin/sh /job/script.sh` (dash). Every tool in the image is available, including `python`.

```sh
ls -l /input
python -c "import duckdb; print(duckdb.sql(\"select count(*) from '/input/data.parquet'\").fetchone()[0])" > /work/count.txt
```

## Limits

| | Default | Setting |
|---|---|---|
| Upload size | 2 GiB | `MAX_UPLOAD_MB` |
| Code size | 256 KiB | `MAX_CODE_KB` |
| Inputs per job | 16 | `MAX_INPUTS` |
| Queued jobs | 10,000 | `MAX_QUEUE` |
| Timeout | 60 s default, 300 s max | `DEFAULT_TIMEOUT_S`, `MAX_TIMEOUT_S` |
| `/work`, `/tmp` | 512 MiB, 256 MiB | `SANDBOX_WORK_MB`, `SANDBOX_TMP_MB` |
| Processes | 256 | `SANDBOX_NPROC` |
| Memory | The worker container's limit | `SANDBOX_MEM_MB` adds an address-space limit |
| stdout / stderr | 1 MiB each | — |
| Returned files | 100 files, 64 MiB total | — |
| `result` | 1 MiB | — |
| Job lifetime | 7 days | `JOB_TTL_S` |
| Unused upload lifetime | 7 days (0 = forever) | `UPLOAD_TTL_DAYS` |
