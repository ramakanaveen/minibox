# Runtime profiles and local runs

A **profile** is an administrator-approved environment for scripts. It bundles:
- a versioned, read-only directory of installed libraries;
- the adapter that starts scripts in that directory;
- the read-only datasets scripts may read.

There are two ways to run a script with a profile, and both go through the same execution code (`exec.rs`):
- **`boxd run`** runs one script on the local machine. It needs no API, worker, queue or `DATA_DIR`.
- **The HTTP API** (`POST /v2/jobs`, [api.md](api.md#v2-profile-jobs)) queues the script for the workers.

The same script and parameters give byte-for-byte the same `result` either way.

## Contents

- [Quick start: the quant demo](#quick-start-the-quant-demo)
- [`boxd run`](#boxd-run)
- [Over HTTP](#over-http)
- [The python-main adapter](#the-python-main-adapter)
- [Exact numbers](#exact-numbers)
- [Configuring profiles](#configuring-profiles)
- [Building a profile version](#building-a-profile-version)
- [Pinning: revisions and snapshots](#pinning-revisions-and-snapshots)

## Quick start: the quant demo

The dev image already installs the demo profile at `/opt/minibox-profiles/quant-demo/1`, its snapshot and `/etc/minibox/profiles.toml`:

```sh
dev/shell.sh
cargo build --release
export PATH=/home/dev/target/release:$PATH MINIBOX_BIN=/home/dev/target/release/minibox
cd /src
boxd run --profile quant-demo \
  --script examples/quant/convert.py \
  --params '{"notional":1000000}' \
  --output /tmp/results
```

The report's `result` is `{"USDNotional": "1085000.0000"}`, and `/tmp/results/result.json` contains the same value.

`examples/quant/` contains:

| Path | |
|---|---|
| `convert.py` | The script: `main(params)` converts a notional with the EUR curve's EURUSD spot. |
| `fixture/` | `QuantLib`, a small **fixture** standing in for an internal pricing library (it is not the public QuantLib). It reads `/input/market.json` and returns exact `Decimal`s. |
| `profile/` | The profile's uv project: `pyproject.toml`, `uv.lock`, and `wheels/` with the fixture's wheel (built from `fixture/`; a test checks the two match). |
| `snapshots/demo-001/market.json` | The synthetic snapshot `{"EUR":{"EURUSD":"1.0850"}}`. |
| `profiles.toml` | The profile configuration the dev image installs. |

Edit the snapshot (or point the profile at another one) and rerun: the result changes, and nothing in minibox or boxd does.

## `boxd run`

```
boxd run --profile NAME --script FILE [OPTIONS]

  --profile NAME        a profile from PROFILES_FILE (default /etc/minibox/profiles.toml)
  --script FILE         the script to run (python-main: defines main(params))
  --params JSON         parameters, a JSON object (default {})
  --params-file FILE    parameters from a JSON file instead
  --input NAME=PATH     also mount a local file or directory at /input/NAME (repeatable)
  --output DIR          copy the files the script left in /work here (new or empty directory)
  --timeout SECS        time limit (default: the profile's)
```

- **Rejected before running (exit 2):**
  - an unknown profile, or a profile whose version isn't installed or whose dataset is missing;
  - parameters that aren't a JSON object, are larger than 64 KiB as written (whitespace counts), nest more than 32 levels deep, or contain a number too large for any float (such as `1e400`: pass it as a string);
  - an input name that isn't a plain file name, appears twice or matches one of the profile's datasets;
  - a script larger than `MAX_CODE_KB`.

  Neither the script nor `--params-file` is read past its limit.
  - a timeout above the cap (see [Timeouts](#timeouts));
  - an `--output` directory that isn't empty.
- **Execution:**
  - The run uses a private directory (mode 0700) under `$TMPDIR`, removed afterwards, including after Ctrl-C or SIGTERM.
  - Before running, `boxd run` checks that the sandbox's required layers work on this host (`REQUIRED_LAYERS`), as a worker does.
  - Outputs are copied with exclusive creation, so an existing file is never replaced.
- **The report** is a single JSON object on stdout. Warnings go to stderr. The report's fields:

  | Field | |
  |---|---|
  | `status` | `succeeded`, `failed`, `timeout`, `error`, `rejected` or `interrupted`. |
  | `error` | Why the run wasn't successful, if it wasn't. |
  | `exit_code` | The script's exit code. |
  | `duration_ms` | How long the run took. |
  | `profile` | `{profile, version, lock_sha256, manifest_sha256, datasets: {name: sha256}}`: exactly what ran. |
  | `result` | `main()`'s return value, or `null`. |
  | `logs` | `{stdout, stderr, stdout_truncated, stderr_truncated}`: the script's output, capped. |
  | `outputs` | The files the script left in `/work`, with their sizes. |
  | `outputs_truncated` | Whether the list of outputs was cut short. |
  | `output_dir` | Where the outputs were copied. |
  | `denials` | Operations the sandbox refused. |
  | `layers` | Which sandbox layers were active. |

- **Exit status:**

  | Exit status | Meaning |
  |---|---|
  | 0 | Succeeded. |
  | 1 | The script failed, or the adapter refused its result. |
  | 124 | Timed out. |
  | 2 | Rejected, or the run couldn't be started. |
  | 130 | Interrupted. |

- **Environment variables** are the same as for the service ([README](../README.md#configuration-environment-variables)): `PROFILES_FILE`, `MINIBOX_BIN`, `DEFAULT_TIMEOUT_S`, `MAX_TIMEOUT_S`, `MAX_CODE_KB`, `SANDBOX_*_MB`, `REQUIRED_LAYERS`. `DATA_DIR` isn't used.

`boxd run` is for the local operator. It can read any local path the operator names, and it can use restricted profiles.

## Over HTTP

The API and the workers both read `PROFILES_FILE` at start-up; restart them to pick up changes. Mount the profiles file, the environments and the snapshots **read-only into both**: the API pins the revision and snapshots at admission, and the workers check them again before every attempt.

```sh
curl -H "Authorization: Bearer $KEY" localhost:8080/v2/profiles
JOB=$(curl -s -H "Authorization: Bearer $KEY" localhost:8080/v2/jobs -d '{
  "profile": "quant-demo",
  "parameters": {"notional": 1000000.50},
  "script": "import QuantLib as qlib\ndef main(params):\n    return params[\"notional\"] * qlib.getCurve(\"EUR\").getSpot(\"EURUSD\")"
}' | jq -r .job_id)
curl -s -H "Authorization: Bearer $KEY" "localhost:8080/v2/jobs/$JOB?wait=30"   # "result":1085000.542500
```

(`jq` rounds big numbers when it prints them; read `result` from the raw response, or use `examples/minibox_client.py`, which keeps every digit.)

**Restricted profiles.** Set `restricted = true` and `allowed_keys = ["batch", …]`. Then only those *named* API keys can see and use the profile, where `API_KEYS` contains entries such as `batch:<secret>`:
- other keys get `403`;
- unnamed keys get `403`;
- every caller gets `403` while authentication is off.

`boxd run` is the local operator and may use any profile.

The **results** of a restricted profile's jobs are restricted too, on `/v1` and `/v2`. Their status, result and files are visible only to the submitting key and the profile's allowed keys; anyone else gets `404`, as for an unknown job.

Restriction controls **who may run** with a profile's libraries and data and who may see the results. It doesn't hide the libraries and data from the scripts that do run: a script can read every library and dataset it is given.

**Uploads of any format.** Upload CSV, JSON, Parquet or anything else with `POST /v2/files`, then name each upload in the job (`"inputs": [{"file_id": "…", "name": "trades.csv"}]`). The script reads it at `/input/trades.csv`. Share inputs (`{"share_path": "…"}`, beneath `SHARE_ROOT`) work too.

## Example: CSV and Parquet with pyarrow

`examples/tables` is an ordinary data job, with no quant library and no SQL. Its `tables-demo` profile has only pyarrow, and the dev image installs it. `value_trades.py` does the following:
- **Reads** `trades.csv` and `prices.parquet`. The prices are exact `decimal128` values.
- **Joins and values:** it joins them on the symbol and values each trade.
- **Writes** `out/valued.parquet` and `out/by_desk.csv`.
- **Returns** exact decimal totals.

```sh
dev/shell.sh -c 'boxd run --profile tables-demo --script examples/tables/value_trades.py \
  --input trades.csv=examples/tables/data/trades.csv \
  --input prices.parquet=examples/tables/data/prices.parquet --params "{\"min_value\": 10000}" --output /tmp/tables-out'
# "result":{"trades":7,"valued":3,"unpriced":["GLOBEX"],
#           "by_desk":{"equities":121506.0000,"rates":163840.6250},"total":285346.6250}
```

Over HTTP, upload both files with `POST /v2/files`, then name them in `inputs`. The result is the same, digit for digit; the tests check this. `examples/tables/make_prices.py` regenerates the Parquet file.

## The python-main adapter

What a job sees:

```text
/job/script.py      the script (read-only)
/job/params.json    the parameters (read-only)
/job/launcher.py    the fixed launcher (runtime/launchers/python_main.py)
/input/<name>       the profile's datasets, then the caller's inputs (read-only)
<environment>       the profile's environment (read-only)
/work               writable; collected afterwards
/tmp                writable; discarded
```

Neither `/opt/runtime` (the v1 environment) nor any other profile is mounted. `PATH` starts with `<environment>/.venv/bin`. If `<environment>/lib` exists, it is put on `LD_LIBRARY_PATH`.

The launcher runs `<environment>/.venv/bin/python -I -B /job/launcher.py`:
1. It loads the script and calls `main(params)` once.
2. If the return value is `None`, it writes no result. Otherwise it writes `/work/result.json`. The value must be plain JSON: dicts with string keys, lists, strings, `int`, `float`, `Decimal`, booleans or `None`. NaN and infinities are refused, and the result can be at most 1 MiB.

The exit code tells you what happened:
- an exception exits 1 with its traceback in `logs.stderr`;
- a missing `main` or an invalid return value is an adapter error. The launcher exits 3 and ends stderr with a `minibox python-main: …` line, and the job reports `adapter error: see logs.stderr`. A script's own `sys.exit(3)` is an ordinary failure (`exit code 3`), not an adapter error.

**Plain scripts.** With the `script` entrypoint (`boxd run --entrypoint script`, or `"entrypoint": "script"` over HTTP), the launcher runs the script top to bottom as `__main__`, like `python script.py`:
- No `main` is needed, and none is called.
- The script may only print or write files.
- It reads `/job/params.json` if it wants the parameters; use `json.load(f, parse_float=Decimal)` to keep them exact.
- A `/work/result.json` it writes is the result.
- Its exit status is the job's: an uncaught exception gives 1, and `sys.exit(n)` gives `n`. There are no adapter errors in this mode, so exit 3 is reported as `exit code 3`.

Parameters only ever travel as a file. They never appear in generated source, process arguments or logs.

## Exact numbers

No number is rounded between the caller and the script, in either direction:

| | |
|---|---|
| Parameters | The JSON text you pass is written to `/job/params.json` byte for byte. boxd parses it only to check its shape. |
| In the script | Integers arrive as `int`, at any size. Numbers with a fraction or exponent arrive as `decimal.Decimal`, exactly as written: `1000000.50` arrives as `Decimal('1000000.50')`. Use `float(x)` if you want a float. |
| Return value | `int` and `Decimal` are written exactly (`Decimal('1085000.542500')` → `1085000.542500`). A `float` is written as Python's shortest round-trip form. |
| Report | `result` is the script's JSON text, embedded as is. Parse the report with a decoder that keeps big numbers if you need them; Python's `json.loads(s, parse_float=Decimal)` does. |

So `{"notional": 1000000.50}` with the quant example gives `{"USDNotional":"1085000.542500"}`, and `{"n": 18446744073709551617}` echoed back stays `18446744073709551617`.

A number beyond the range of any float, such as `1e400`, is rejected rather than passed on. Pass such values as strings.

## Configuring profiles

Profiles are configured in `PROFILES_FILE` (default `/etc/minibox/profiles.toml`):
- **Missing file:** there are no profiles.
- **When it's read:** the service reads the file when it starts, and `boxd run` reads it on every run.
- **Kubernetes:** mount the file from a ConfigMap, with the environments at `/opt/minibox-profiles` and the snapshots at `/srv/minibox-snapshots` as read-only volumes.

```toml
[profiles.quant-demo]
version = "1"                                   # letters, digits, - _ .
adapter = "python-main"                         # the only adapter so far
environment = "/opt/minibox-profiles/quant-demo/1"
imports = ["QuantLib"]                          # checked when the version is built
timeout_s = 30                                  # default timeout (else DEFAULT_TIMEOUT_S)
max_timeout_s = 60                              # cap (never above MAX_TIMEOUT_S)
# restricted = true                             # API only: just these named keys…
# allowed_keys = ["batch"]                      # …(boxd run may always use it)

[profiles.quant-demo.datasets]
"market.json" = "/srv/minibox-snapshots/demo-001/market.json"   # /input/market.json
```

Loading fails, naming the profile, in any of these cases:
- an unknown field or adapter;
- a relative path, or a path containing `.` or `..`;
- an environment or dataset that overlaps `/usr`, `/bin`, `/sbin`, `/lib*`, `/opt/runtime` or `DATA_DIR`;
- an environment under a path the sandbox mounts over (`/tmp`, `/work`, `/input`, `/job`, `/dev`, `/etc`, `/proc`);
- a dataset inside the environment;
- a dataset name that isn't a plain file name;
- `timeout_s` above `max_timeout_s`;
- `allowed_keys` without `restricted = true`.

### Timeouts

The timeout is the first of these that is set:
1. the caller's `--timeout`;
2. the profile's `timeout_s`;
3. `DEFAULT_TIMEOUT_S`.

The cap is `max_timeout_s` if the profile sets it, and never more than `MAX_TIMEOUT_S`. A request above the cap is rejected, not reduced.

## Building a profile version

Each version is built from a uv project:

| Path | |
|---|---|
| `pyproject.toml`, `uv.lock` | The approved libraries, locked. |
| `wheels/` | Local and supplied libraries as wheels, referenced with `[tool.uv.sources]` path entries. Reference wheels, not source directories: a source directory needs its build backend (such as hatchling) at build time, so it can't be built offline. Commit the wheels. Note that `uv build -o wheels` also writes `wheels/.gitignore` containing `*`; delete it, or git silently leaves the wheel out. |
| `lib/` (optional) | Native libraries that aren't inside the wheels. They're copied to `ENVIRONMENT/lib`, which runs (and the import check) put on `LD_LIBRARY_PATH`. |

```sh
cd examples/quant/profile && uv lock        # whenever dependencies change
deploy/build-profile.sh examples/quant/profile /opt/minibox-profiles/quant-demo/2 QuantLib
```

`build-profile.sh SOURCE ENVIRONMENT [MODULE...]` runs these steps:
1. **Exclusive ownership.** It takes `.<version>.build-lock` beside the environment, so two builds of one version can't run at once.
2. **Immutability and ownership.** The script creates the version directory itself and marks it at once with `.minibox-build-in-progress`. It refuses:
   - a version that has already been built;
   - paths that every sandbox shares or hides;
   - **any existing directory without that marker**, even an empty one, and any symlink. It never removes these; delete them yourself or choose another version.

   To change a profile, build a new version and point the profile at it.
3. **Install.** It runs `uv sync --frozen --no-dev --no-editable` into `ENVIRONMENT/.venv`, copies `uv.lock` and `lib/`.
4. **Import check.** It runs `boxd check-env ENVIRONMENT MODULE...`, which imports each module in a sandbox set up by the same code as `boxd run`: the same mounts, `PATH` and `LD_LIBRARY_PATH`. It needs `BOXD_BIN` (default `boxd`) and `MINIBOX_BIN`.
5. **Publish**, in this order:
   1. make everything in the tree read-only (symlinks such as `.venv/bin/python` are not followed);
   2. move the build manifest `ENVIRONMENT/minibox-profile.json` into place;
   3. remove the marker;
   4. lock the top directory.

A version is ready only when all three hold:
- its manifest exists;
- its marker is gone;
- its top directory has no write permission bits, or is on a filesystem mounted read-only (such as a read-only Kubernetes volume).

Profiles refuse anything else, so a run never sees a half-built or still-writable environment.

What happens when a build doesn't finish:
- **A failed build** removes its directory.
- **An interrupted build** (a crash or `kill -9`) leaves its marker behind, even if it got as far as writing the manifest. The next build of that version recognises the marker and replaces the directory.

- **A build interrupted between removing the marker and locking the top directory** is refused by runs, because the directory is still writable. Running the same build command again finishes publishing: it only removes write bits and never deletes anything.

The manifest records:
- the profile's name and version (by default, the last two components of the path; override them with `PROFILE_NAME` and `PROFILE_VERSION`);
- `lock_sha256`;
- the Python version and every installed package with its version;
- `installed_sha256`, a digest of every installed file's hash from each package's `RECORD`;
- the hashes of the source wheels and the native libraries;
- the imports, and whether the import check passed;
- the build time.

### Offline builds

`OFFLINE=1 deploy/build-profile.sh …` makes no network access at all:
- `UV_OFFLINE=1`.
- `UV_NO_BUILD=1`: every package must be a wheel, so no build backend is needed.
- `UV_PYTHON_DOWNLOADS=never`.

Provision these beforehand:
- every dependency as a wheel in `wheels/`, or in a wheelhouse given with `UV_FIND_LINKS`, or already in the uv cache;
- a Python under `/usr` that satisfies `requires-python`. The sandbox mounts `/usr`, so the environment's interpreter link keeps working there.

The tests build the quant example and a native-library profile this way, from an empty uv cache.

### Python

Without `OFFLINE`, if the host lacks a Python that satisfies `requires-python`, uv downloads one into `ENVIRONMENT/python`, inside the read-only mount. Offline, a Python the host lacks isn't supported yet: install it under `/usr` instead, for example in the image.

### Builds inside `docker build`

Sandboxes can't run inside `docker build`, so the dev image builds the demo with `SKIP_IMPORT_CHECK=1`. The manifest then records `"import_check": "skipped"`, and the tests run the check inside the sandbox instead.

## Pinning: revisions and snapshots

When a run is admitted, `boxd run` records exactly what it uses, and the report's `profile` shows it:
- **The revision:** the profile's `version` together with `lock_sha256`, the SHA-256 of `<environment>/uv.lock`, and `manifest_sha256`, the SHA-256 of the build manifest. The manifest changes whenever the installed packages change, even if `uv.lock` stays the same.
- **Each dataset:** the SHA-256 of the file's contents.

Both are checked again right before the run starts, and the run is refused if anything has changed:
- `profile revision unavailable`: the profile's version, lockfile or manifest changed, or the build never finished;
- `dataset snapshot unavailable`: a dataset changed or disappeared.

HTTP jobs follow the same rules:
- **The API** records the pins at admission. The job's status shows them under `profile`.
- **Workers** check the pins again before every attempt, including retries after a crash. A retry never silently uses different libraries or data: a job whose snapshot changed while it was queued ends with `dataset snapshot unavailable`, while jobs admitted after the change use the new snapshot.

The API and workers cache dataset hashes in `DATA_DIR/cache/datasets/`, keyed by path, size, mtime and inode, so large snapshots aren't rehashed for every job. `boxd run` doesn't use the cache: it hashes the files on every run.
