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

> **Status:** implemented on `feature/runtime-profiles`; see [profiles.md](profiles.md). The work comprises:
> - `boxd run` and `boxd check-env`;
> - the quant-demo profile;
> - `deploy/build-profile.sh`;
> - `tests/run.rs`.
>
> Review fixes are included:
> - exact numbers in parameters and results;
> - raw size limits applied before reading;
> - offline builds;
> - build manifests and publication only after a build completes;
> - an import check that matches execution.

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

> **Status:** implemented. Profiles are loaded from `PROFILES_FILE` by `boxd run`, the API and the workers. Builds are published atomically by `deploy/build-profile.sh`; a version is ready only once it is read-only and has its manifest. Restricted profiles are limited to named API keys (`API_KEYS=name:secret`, `allowed_keys`). See [profiles.md](profiles.md).

A **profile** names the environment a script sees. A **runtime adapter** prepares the script and fixed invocation for that environment. Many profiles can use the same Python adapter. Start with a local configuration file and the existing runtime packaging. No plugin server or dynamic package installer is needed.

Example administrator configuration, using illustrative installation paths and versions.

```toml
# /etc/minibox/profiles.toml (PROFILES_FILE)
[profiles.quant-demo]
version = "1"
adapter = "python-main"
environment = "/opt/minibox-profiles/quant-demo/1"
imports = ["QuantLib"]  # checked in the real sandbox when the environment is built
timeout_s = 30          # default for this profile
max_timeout_s = 60      # optional cap; never above the deployment's MAX_TIMEOUT_S
restricted = false      # true: only the API keys named in allowed_keys may use it
# allowed_keys = ["batch"]

[profiles.quant-demo.datasets]
"market.json" = "/srv/minibox-snapshots/demo-001/market.json"
```

- Package dependencies offline at build or deployment time in a versioned environment. Include a documented way to install a supplied wheel and its native dependencies. Verify imports in the actual sandbox. Keep the fixture out of the default Python environment.
- Use the selected environment's interpreter and a fixed launcher. Map only selected runtime resources and datasets read-only. [Sandbox defaults](../crates/sandbox/src/config.rs) already expose `/opt/runtime` and system directories. Place private profiles outside shared mounts. Verify sibling profiles are absent even when a script inspects paths directly. Separate Python import paths alone do not provide filesystem isolation.
- Authorise profile selection before admission. Default to ordinary profiles. Require explicit administrator opt-in and caller authorisation for restricted profiles, including on deployments with optional authentication. Do not accept arbitrary interpreter paths, host paths, install commands, environment variables or launch arguments from HTTP clients.
- Resolve and record the profile ID, immutable revision and dataset snapshot IDs at admission. Workers and retries must use that revision or report that it is unavailable. Never silently substitute a newer environment. Keep local execution simple by resolving the same configuration directly.
- Assume a script can inspect and copy every library and dataset it can access. Read-only mounts protect integrity. They provide no secrecy from the script. Exclude secrets, credentials and libraries whose contents callers must never see. Keep networking disabled. Fetch any live data upstream and supply a snapshot.
- Respect deployment ceilings and existing output, storage, process and time limits. Reject unsupported overrides. Do not promise per-job memory enforcement where only a container-wide cap exists.

### Settled design decisions

These six choices are decided. Implement them as written, so the design stays simple and needs no infrastructure beyond the host and `DATA_DIR`.

**1. Revisions are versioned directories, fingerprinted by their lockfile and build manifest.**
- A profile revision is its `version` string. Its environment directory (`/opt/minibox-profiles/<name>/<version>`) is immutable once published. Any change, even one package, is a new version in a new directory.
- The build writes `<environment>/minibox-profile.json` as its last step. This build manifest records:
  - the profile's name and version;
  - `lock_sha256`;
  - the Python version and the installed packages;
  - a digest of the installed files, taken from each package's `RECORD`;
  - the hashes of the wheels and native libraries.

  Its presence marks the version complete. An environment without one, or built for another name or version, is unavailable. *(Added after review: the same `uv.lock` can be rebuilt from different local library contents.)*
- At admission, record `profile`, `version`, `lock_sha256` (the SHA-256 of `<environment>/uv.lock`) and `manifest_sha256` in the job spec.
- Before every attempt, the worker (and `boxd run`) recomputes both. If the profile, the version, the lockfile or the manifest is missing or different, the job ends with `error: profile revision unavailable`. Never substitute another revision, and don't hash the whole environment tree on each run.

**2. Dataset snapshot ids are content hashes.**
- A dataset is a single read-only file. Its snapshot id is the SHA-256 of its contents, recorded per dataset name at admission.
- Each attempt verifies that the file still has that hash before it is bound; otherwise `error: dataset snapshot unavailable`.
- To avoid rehashing large files, cache hashes in `DATA_DIR/cache/datasets/<sha256 of path>.json`, keyed by path, size, modification time and inode. Rehash when any of these change.
- Directories as datasets are out of scope for now.

**3. Restricted profiles are granted to named API keys.**
- `API_KEYS` also accepts `name:secret` entries. Plain `secret` entries keep working; they are authenticated but have no name.
- Ordinary profiles are available to every caller the API accepts.
- A profile with `restricted = true` is available only to keys named in its `allowed_keys`. An unnamed key, a key that isn't listed, or a deployment with authentication off (`API_KEYS` empty) gets `403`. An unknown profile gets `400`.
- `boxd run` is the local operator acting on their own host and configuration, so it may use restricted profiles.

**4. A profile's `timeout_s` is its default; ceilings are explicit.**
- A job without a timeout gets the profile's `timeout_s`, otherwise the deployment's `DEFAULT_TIMEOUT_S`.
- A caller may request any timeout up to the profile's `max_timeout_s` (if set) and never above `MAX_TIMEOUT_S`. Larger requests are rejected with `400`, not silently clamped.

**5. Each profile version is built from a `uv` project, offline.**
- The source of a version is a `uv` project: `pyproject.toml`, `uv.lock`, and a `wheels/` folder for supplied wheels, referenced with `[tool.uv.sources]` path entries.
- One documented script builds it into the environment directory:
  - `uv sync --frozen --no-dev` with `UV_PROJECT_ENVIRONMENT=<environment>/.venv`;
  - `UV_PYTHON_INSTALL_DIR=<environment>/python`, so a Python version the host lacks is installed inside the mounted directory;
  - the lockfile is copied to `<environment>/uv.lock`.
- Native libraries must ship inside the wheels (manylinux) or under `<environment>/lib`. The adapter adds that directory to `LD_LIBRARY_PATH`.
- The build ends by importing the profile's `imports = [...]` list through the real sandbox with only that profile mounted, set up exactly as for a run (`boxd check-env`, which shares the run's argument builder, including `LD_LIBRARY_PATH`). A failed import fails the build.
- Builds can run fully offline (`OFFLINE=1`):
  - local libraries are referenced as wheels, so no build backend is needed;
  - source builds and Python downloads are refused;
  - the Python must already be present.
- One builder per version, under a lock file. The build creates and marks its own directory (`.minibox-build-in-progress`), and only a marked directory is ever replaced. A version is ready once its manifest is in place, its marker removed and its top directory read-only (or on a read-only mount). An interrupted publication is finished by running the build again.
- Use `uv` only: no pip, no plain venv.

**6. Profiles come from one TOML file, read at start-up.**
- `PROFILES_FILE`, default `/etc/minibox/profiles.toml`. If the file is missing, there are no profiles and v1 behaves exactly as before.
- The API and workers read it at start-up, so changes need a restart. `boxd run` reads it on every run.
- Validation refuses to start, with a clear message, when:
  - an adapter is unknown;
  - a path is relative;
  - an environment or dataset lies under a path every sandbox already sees (`/usr`, `/bin`, `/sbin`, `/lib*`, `/opt/runtime`) or under `DATA_DIR`;
  - an environment lies under a path the sandbox mounts over (`/tmp`, `/work`, `/input`, `/job`, `/dev`, `/etc`, `/proc`);
  - two datasets in one profile share a name.
- On Kubernetes or OpenShift, mount the file from a ConfigMap at `/etc/minibox`. Mount environments and snapshots from read-only volumes at `/opt/minibox-profiles` and `/srv/minibox-snapshots`, in the API and the workers. The API needs them for the admission fingerprints.

**Supporting changes this requires:**
- **The sandbox crate (small and backward compatible).** Add a `minibox run` option that leaves out the default `/opt/runtime` mount, so a profile job sees only its own environment (plus the system directories) via `--ro`. Existing command lines keep their current behaviour.
- **The service crate.** It may add a small TOML parser dependency. That's a library, not infrastructure. No other new dependencies are needed for these decisions.

## 3. Share one execution path

> **Status:** implemented for profile jobs. `boxd run`, `boxd check-env` and the worker all run profile jobs through `exec.rs`, which handles preparation, `minibox` arguments, the outcome and the exact result. Pins are checked again before every attempt. Plain scripts run with the `script` entrypoint, which needs no `main()`.
>
> **Reviewed and deferred:** v1 `kind`s keep their own argument builder (`sandbox::build_args`), whose exact command line is pinned by a test.
> - **Already shared:** the limits and copy-out prefix (`sandbox::base_args`), the `minibox` invocation with an empty environment, outcomes and exact result reading.
> - **Not yet moved:** turning v1 kinds into adapters over a built-in `/opt/runtime` profile would change no behaviour, but it touches persisted v1 jobs, so it is left for a separate change.

Use small modules within the service crate. The local command and [worker](../crates/service/src/worker.rs) should both call the same preparation, sandbox invocation and result collection code. Keep queue claims and retries in the worker.

1. Validate common fields, resolve the profile and prepare named file bindings. Accept zero or more inputs. Keep caller parameters as a bounded JSON object. Validate the size and nesting before admission.
2. Let the adapter choose the script filename, launcher, fixed argument vector and any adapter-specific validation. Move language-specific branches out of the shared [sandbox argument builder](../crates/service/src/sandbox.rs).
3. Bind the script and `/job/params.json` read-only. Provide data under `/input`, collect files from `/work` and discard `/tmp`. Keep parameters out of generated source, shell expansion, process arguments inside the sandbox and service logs.
4. For `python-main`, the packaged launcher runs **inside** the sandbox. It loads the submitted module, calls `main(params)` once and writes its JSON-compatible return value to `/work/result.json`. Use a function because a top-level Python `return` is invalid. Treat exceptions and invalid or oversized return values as explicit adapter failures. Bound the entire encoded result to 1 MiB. A script's output is always untrusted.
5. Retain plain Python and shell scripts that only print or produce files. They require no function or result file. Preserve DuckDB input order, alias validation and preview conventions inside its adapter. Only that adapter should assign SQL meaning to filenames.
6. Return status, exit code, duration, bounded stdout and stderr, truncation flags, output paths and sizes, and optional structured result. Keep report data separate from user-controlled return values. Only publish files belonging to the committed attempt.

## 4. Generalise data files and expose the optional API

> **Status:** implemented.
> - `POST /v2/files` (any format, stored as `files/<sha256>.data` beside Parquet), `GET /v2/profiles`, `POST /v2/jobs`, `GET /v2/jobs/{id}` and downloads ([api.md](api.md#v2-profile-jobs)).
> - v1 is unchanged except that `result` is now exact.
> - Integration tests show that `boxd run` and HTTP give identical results digit for digit.
> - **Mixed files:** `examples/tables` (profile `tables-demo`, pyarrow only) values CSV trades at Parquet prices. It writes Parquet and CSV and returns exact decimal totals, identically over HTTP and through `boxd run`.
> - **Restricted results:** jobs of restricted profiles are visible only to their submitter and the allowed keys, on both API versions.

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
