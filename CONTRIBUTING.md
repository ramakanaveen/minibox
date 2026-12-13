# Contributing

Thanks for helping. A sandbox is only as good as its weakest change, so this guide is mostly about how to change things without weakening anything.

**Found a way out of the sandbox?** Please don't open a public issue. See [SECURITY.md](SECURITY.md).

## Setup

You need Linux, or Docker on any OS. Everything runs in the dev container:

```bash
dev/test.sh                     # build + every test (needs Docker); pass cargo test args to filter
dev/test.sh -p minibox escape   # e.g. only the escape suite
dev/shell.sh                    # a Linux shell; `cargo build --release` puts binaries in /home/dev/target/release
deploy/e2e.sh                   # the docker compose deployment, end to end
```

On a Linux host with user namespaces and Landlock you can also run `cargo test` directly. No services are needed: each service test gets its own temporary `DATA_DIR`, which also holds its queue.

Formatting and lints (CI fails on either):

```bash
dev/shell.sh -c 'cargo fmt --all'                                        # format
dev/shell.sh -c 'cargo clippy --release --all-targets -- -D warnings'    # lint
```

## Ground rules

1. **Every change comes with tests.** A bug fix gets a test that fails without the fix. A sandbox change that could affect containment also gets an escape test (below).
2. **Never weaken a layer to make something work.** If a job needs a syscall or a path, allow exactly that, explain why in the commit message, and add a test showing the dangerous neighbours are still blocked.
3. **Keep the sandbox crate dependency-free.** `crates/sandbox` depends on `libc` only. Every dependency is code running in the supervisor next to attacker-controlled input.
4. **Docs move with code:** README, the files in `docs/`, `CLAUDE.md` and doc comments, in the same change.
5. **All tests pass before you commit** (`dev/test.sh`). CI runs them on x86_64 and arm64, plus `deploy/e2e.sh`.

## Repository layout

| Path | |
|---|---|
| `crates/sandbox` | The `minibox` sandbox library and CLI. See [docs/architecture.md](docs/architecture.md#inside-one-sandbox). |
| `crates/service` | `boxd`: API, queue and workers. |
| `runtime/` | The Python environment inside sandboxes (`uv`: `pyproject.toml`, `uv.lock`) and `sql_runner.py`. |
| `deploy/` | Dockerfile, compose, Kubernetes, the worker seccomp profile, e2e test. |
| `examples/` | API client; `quant/`, the runtime-profile demo (fixture library, uv project, snapshot, script). |
| `dev/` | Dev-container scripts. |
| `docs/` | Architecture, API, operations, LLM integration, threat model. |
| `legacy/v1/` | The first prototype, kept for reference only (not built). |

## Tests

| Suite | File | What it checks |
|---|---|---|
| Unit | `src/**` (`#[cfg(test)]`) | Pure logic: BPF generation (with a small BPF interpreter), path rules, validation, report JSON. |
| Escape | `crates/sandbox/tests/escape.rs` | Hostile code against the real sandbox. |
| Functional | `crates/sandbox/tests/functional.rs` | Real Python, SQL and shell jobs over real Parquet files. |
| Service | `crates/service/tests/service.rs`, unit tests in `queue.rs` and `fslock.rs` | API router + the file queue + real workers + real sandboxes: claim and admission races across processes, crash recovery, retention, graceful shutdown. |
| Local runs | `crates/service/tests/run.rs` | `boxd run` with the installed quant-demo profile: exact result, exact numbers both ways, snapshot pinning, only the profile's environment visible, parameters as data, failures, timeouts, rejections (raw size limits), interrupt cleanup. Also `deploy/build-profile.sh`: offline builds from an empty cache, native libraries, import check matching runs, immutability, interrupted and concurrent builds. Profile config/pinning unit tests are in `profiles.rs`. |
| Runtime | `runtime/tests/` | The SQL runner (input order, view names, exact values, streaming), the python-main launcher (exact `int`/`Decimal` in and out) and the quant example's wheel (pytest via `uv`; `dev/test.sh` runs it first). |
| End to end | `deploy/e2e.sh` | The compose deployment: 50 jobs on 3 workers, a killed worker, the example client. |

### Writing an escape test

Escape tests are organised by **attacker goal** (read host files, write outside scratch, reach the network, touch host processes…), not by mechanism.

Each goal test runs its attacks under every layer configuration in `VARIANTS`:
- all layers on;
- `--disable landlock`;
- `--disable seccomp`;
- `--disable sentry`.

The attack must be blocked in **every** variant. That's how we know the layers are independent and no single layer is quietly doing all the work.

To add an attack:
- **Same goal as an existing test:** add it to that test's script.
- **New goal:** add a new `#[test]` that loops over `VARIANTS`.

Print a clear `ESCAPED <what>` marker on success and assert it never appears. Mechanism tests, such as "these syscalls return `EPERM`", belong in `dangerous_syscalls_are_refused` and only need to pass with all layers on.

## Extending the syscall allow-list

When legitimate code fails with `ENOSYS` ("Function not implemented"):

1. Reproduce it in learn mode, which logs missing syscalls instead of refusing them:

   ```bash
   dev/shell.sh
   cargo build --release
   M=/home/dev/target/release/minibox
   $M --learn -- python3 -c "import the_library; ..."
   ```

2. For each logged call, decide:
   - **Harmless** (no new kernel attack surface, can't affect anything outside the sandbox): add it to `ALLOW` in `crates/sandbox/src/seccomp/table.rs`. Use `ALLOW_ARCH` for x86_64-only calls, or `ALLOW_NEW` with the raw number if `libc` doesn't define it yet.
   - **Needs argument limits:** add a rule in `seccomp/filter.rs`, as `clone`, `socket` and `ioctl` have.
   - **Risky** (kernel attack surface or a cross-process effect): don't allow it. Add it to `DENY` so it fails fast with `EPERM`.
3. Add or extend a test that uses the call.
4. Regenerate the worker container profile and commit it:

   ```bash
   dev/shell.sh -c 'cargo build --release -q && /home/dev/target/release/minibox docker-seccomp' > deploy/worker-seccomp.json
   ```

5. Note the change in the commit message: which call, why it's needed and why it's safe.

## Changing the Python runtime

The runtime is managed with `uv`; don't use `pip`.

```bash
cd runtime
uv add <package>          # updates pyproject.toml and uv.lock
```

Rebuild the images (`dev/test.sh` does this) and run the functional tests. Large native packages may need new syscalls; see above.

## Commit and pull request checklist

- [ ] `dev/test.sh` passes.
- [ ] `cargo fmt --all -- --check` and `cargo clippy --release --all-targets -- -D warnings` are clean.
- [ ] New behaviour has tests; containment changes have escape tests across all variants.
- [ ] `deploy/worker-seccomp.json` regenerated if the allow-list changed.
- [ ] README / `docs/` / `CLAUDE.md` updated.
- [ ] No new dependencies in `crates/sandbox`.
