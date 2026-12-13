# Build instructions for Minibox · Scripts, approved libraries and data files

Build a small Linux application that runs an untrusted script in a fresh sandbox, gives it access to approved libraries, explicit parameters and read-only data, and collects results. Someone with a local script should be able to run it without starting an HTTP server or connecting to another service. The same execution path should serve remote callers.

**First milestone** — A caller selects a preinstalled Python environment, supplies a notional and runs the example below offline. Changing the library or the dataset must require no edits to Minibox's execution engine.

This is a build plan. The commands and v2 requests below are proposed interfaces. See the [current API](api.md), [architecture](architecture.md) and [threat model](threat-model.md) for existing behaviour.

## Start from the current workspace

- Keep the two crates. [minibox](../crates/sandbox/src/main.rs) is the low-level Rust sandbox CLI and library. Preserve its independent use, existing command line and minimal dependencies.
- [boxd](../crates/service/src/main.rs) currently offers `api`, `worker` and `all`. Keep them working. The v0.3 [queue](../crates/service/src/queue.rs) and [file locks](../crates/service/src/fslock.rs) already coordinate through `DATA_DIR`. Keep local disk sufficient for `boxd all`. Preserve shared-storage deployments, attempt ownership, upload pins and committed output selection.
- Reuse the current filesystem queue. Do not introduce Redis, a database, a second scheduler, a new isolation backend or a required LLM service. Do not add pricing or market-data logic to either Rust crate.
- The current [job model](../crates/service/src/model.rs) selects Python, SQL or shell. The [upload store](../crates/service/src/store.rs) assumes Parquet. Move these choices to adapters and input policy while preserving v1 behaviour.

## 1. Build a working local example first

Ship an example profile called `quant-demo`, a small **fixture** Python module named `QuantLib`, a synthetic snapshot and a script. The module stands in for the user's internal library. The example API makes no assumptions about the public QuantLib package. No proprietary package, market feed or credentials are needed for tests.

`examples/quant/convert.py`

```python
import QuantLib as qlib

def main(params):
    notional = params["notional"]
    curve = qlib.getCurve("EUR")
    spot = curve.getSpot("EURUSD")
    return {"USDNotional": str(notional * spot)}
```

Use the fixture snapshot `{"EUR":{"EURUSD":"1.0850"}}`. The example library reads the selected snapshot from `/input/market.json` and returns a Python Decimal constructed from the stored string. With integer notional 1000000, the expected result is `{"USDNotional":"1085000.0000"}`. Keep the exact decimal representation in this example. The caller can change the snapshot and rerun the same script. Minibox itself never interprets the rates.

Add a one-shot `boxd run` command in the service crate so the low-level sandbox stays generic. Run from the project root with the demo profile installed.

```sh
boxd run --profile quant-demo \
  --script examples/quant/convert.py \
  --params '{"notional":1000000}' \
  --output ./results
```

The demo profile supplies the snapshot. Also support repeatable `--input NAME=PATH` for caller-owned files and a JSON parameter file for larger values. Local paths are supplied by the local operator only. Reject duplicate names, including collisions with profile datasets. Use a private run directory, honour existing limits and preflight checks, collect only approved outputs, and clean up on completion or interruption. Keep existing destination files safe from accidental replacement.

Print one machine-readable execution report to stdout, with script logs represented separately inside the report. Return a nonzero process status for failed or timed-out execution. Write a test that runs this command with no API, worker daemon, queue consumer or remote storage present.

## 2. Implement small, administrator-controlled profiles

A **profile** names the environment a script sees. A **runtime adapter** prepares the script and fixed invocation for that environment. Many profiles can use the same Python adapter. Start with a local configuration file and the existing runtime packaging. No plugin server or dynamic package installer is needed.

Example administrator configuration, using illustrative installation paths and versions.

```toml
[profiles.quant-demo]
version = "1"
adapter = "python-main"
environment = "/opt/minibox-profiles/quant-demo/1"
timeout_s = 30

[profiles.quant-demo.datasets]
"market.json" = "/srv/minibox-snapshots/demo-001/market.json"
```

- Package dependencies offline at build or deployment time in a versioned environment. Include a documented way to install a supplied wheel and its native dependencies. Verify imports in the actual sandbox. Keep the fixture out of the default Python environment.
- Use the selected environment's interpreter and a fixed launcher. Map only selected runtime resources and datasets read-only. [Sandbox defaults](../crates/sandbox/src/config.rs) already expose `/opt/runtime` and system directories. Place private profiles outside shared mounts. Verify sibling profiles are absent even when a script inspects paths directly. Separate Python import paths alone do not provide filesystem isolation.
- Authorise profile selection before admission. Default to ordinary profiles. Require explicit administrator opt-in and caller authorisation for restricted profiles, including on deployments with optional authentication. Do not accept arbitrary interpreter paths, host paths, install commands, environment variables or launch arguments from HTTP clients.
- Resolve and record the profile ID, immutable revision and dataset snapshot IDs at admission. Workers and retries must use that revision or report that it is unavailable. Never silently substitute a newer environment. Keep local execution simple by resolving the same configuration directly.
- Assume a script can inspect and copy every library and dataset it can access. Read-only mounts protect integrity. They provide no secrecy from the script. Exclude secrets, credentials and libraries whose contents callers must never see. Keep networking disabled. Fetch any live data upstream and supply a snapshot.
- Respect deployment ceilings and existing output, storage, process and time limits. Reject unsupported overrides. Do not promise per-job memory enforcement where only a container-wide cap exists.

## 3. Share one execution path

Use small modules within the service crate. The local command and [worker](../crates/service/src/worker.rs) should both call the same preparation, sandbox invocation and result collection code. Keep queue claims and retries in the worker.

1. Validate common fields, resolve the profile and prepare named file bindings. Accept zero or more inputs. Keep caller parameters as a bounded JSON object. Validate the size and nesting before admission.
2. Let the adapter choose the script filename, launcher, fixed argument vector and any adapter-specific validation. Move language-specific branches out of the shared [sandbox argument builder](../crates/service/src/sandbox.rs).
3. Bind the script and `/job/params.json` read-only. Provide data under `/input`, collect files from `/work` and discard `/tmp`. Keep parameters out of generated source, shell expansion, process arguments inside the sandbox and service logs.
4. For `python-main`, the packaged launcher runs **inside** the sandbox. It loads the submitted module, calls `main(params)` once and writes its JSON-compatible return value to `/work/result.json`. Use a function because a top-level Python `return` is invalid. Treat exceptions and invalid or oversized return values as explicit adapter failures. Bound the entire encoded result to 1 MiB. A script's output is always untrusted.
5. Retain plain Python and shell scripts that only print or produce files. They require no function or result file. Preserve DuckDB input order, alias validation and preview conventions inside its adapter. Only that adapter should assign SQL meaning to filenames.
6. Return status, exit code, duration, bounded stdout and stderr, truncation flags, output paths and sizes, and optional structured result. Keep report data separate from user-controlled return values. Only publish files belonging to the committed attempt.

## 4. Generalise data files and expose the optional API

Keep the [v1 routes](../crates/service/src/api.rs), persisted jobs, upload IDs and downloads compatible. Add a thin v2 mapping to the same execution path. Avoid a second execution implementation.

- Accept raw bytes at `POST /v2/files` subject to size and configured upload policies. Support Parquet, CSV and JSON fixtures. Preserve v1 Parquet checks. Keep names separate from SHA-256 content IDs. Resolve both new format-neutral objects and existing `files/<sha256>.parquet` objects consistently in lookup, deduplication, pinning, mounting and expiry.
- Accept `POST /v2/jobs` as below. A profile selects its adapter, so callers never need to specify a second language or executable. Allow named uploads and existing configured share inputs. The request may omit input files when the profile supplies everything needed.

```json
{
  "profile": "quant-demo",
  "parameters": {"notional": 1000000},
  "script": "import QuantLib as qlib\n\ndef main(params):\n    spot = qlib.getCurve('EUR').getSpot('EURUSD')\n    return {'USDNotional': str(params['notional'] * spot)}",
  "inputs": [],
  "limits": {"timeout_s": 20}
}
```

- Return HTTP 202 and a job ID. Reuse status polling and file downloads under `/v2/jobs/{id}` and `/v2/jobs/{id}/files/{path}`. Map legacy v1 `kind`, `code`, `timeout_s`, `files` and `result` at the boundary. Preserve old scripts without wrapping them as functions.
- Demonstrate a second, ordinary Python script reading named Parquet and CSV inputs and writing multiple files. No quant profile or SQL knowledge should be necessary. Update the [example client](../examples/minibox_client.py), README, API and operations guides with runnable examples and profile installation instructions.

## Completion checklist

- Run the quant example through the local command and `boxd all`. Verify the same exact result. Change only the snapshot and verify the calculation changes. Confirm the fixture is imported from the installed environment.
- Run a custom-library job with no uploaded files, a mixed-file transformation, a stdout-only job, a failed script and a timeout. Check logs, outputs and cleanup.
- Test malformed or oversized parameters, parameter strings containing quotes and newlines, invalid returns, unknown or unauthorised profiles, missing revisions and filename collisions. Confirm rejected jobs leave no queue entries or pins.
- Verify profile isolation across two runs, read-only libraries and inputs, no worker secrets, no network access and existing output limits. Confirm that retries keep the same profile revision and publish one attempt's outputs.
- Exercise v1 compatibility, old and new storage layouts, concurrent upload expiry, worker recovery and the existing sandbox tests. Run `dev/test.sh`, `deploy/e2e.sh` and the repository's formatting and lint checks. Record what ran and any remaining gaps.
- Deliver the smallest working local example first. Keep deployment orchestration, LLM integration, live market connectivity and financial validation outside this work.
