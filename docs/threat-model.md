# Threat model

## What we protect

- **The host and the worker**: files, processes, credentials (API keys, cloud metadata), the shared `DATA_DIR` (uploads, other jobs, the queue) and the network.
- **Other jobs**: their inputs, code and outputs, which share `DATA_DIR`.
- **The service's availability**: one job must not starve or crash the others.

## Attacker

Fully controls the job's code. This includes LLM-written code turned hostile by prompt injection hidden in the data. The attacker can run any instruction and any allowed syscall, from any number of threads and processes, for the whole time limit.

The attacker also controls the content of its own inputs and outputs. It does **not** control the API's other clients or the deployment.

## Layers and what each stops

Every goal below is tested in `crates/sandbox/tests/escape.rs` with all layers on, and again with Landlock, seccomp and the Sentry each turned off in turn.

| Attack goal | Stopped by (independently) |
|---|---|
| Read host files or other jobs' data | Mount namespace + private root; Landlock; Sentry (opens resolved `RESOLVE_IN_ROOT` in the job's root) |
| Write outside `/work` and `/tmp` | Read-only binds; Landlock; Sentry (writes must land on the job's tmpfs) |
| Reach the network (the API, cloud metadata, internet) | Empty network namespace; seccomp (AF_UNIX only); Landlock (no TCP) |
| See, signal or trace host processes | PID namespace; Landlock signal scoping; seccomp (`ptrace`, `pidfd_*`, `process_vm_*`, `kcmp`) |
| Read the worker's environment or arguments | Supervisor runs minibox with an empty environment; init scrubs its inherited argv/env and is non-dumpable; `/proc` is off by default |
| Gain privileges | Unprivileged user namespace; all capabilities dropped and securebits locked; `no_new_privs` |
| Attack the kernel through rare syscalls | seccomp allow-list (`io_uring`, `bpf`, `userfaultfd`, `perf_event_open`, keyrings, mount APIs, namespaces...) |
| Starve the worker | Timeout (kills the PID namespace); `RLIMIT_NPROC`/`FSIZE`/`CPU`; size-capped tmpfs; container memory limit with the job as preferred OOM victim; capped stdout/stderr |
| Smuggle things out through outputs | Copy-out takes regular files only (no symlinks, FIFOs, devices), with count and size caps, and runs after every job process is dead |
| Escape through a NAS share | `share_path` validated by the API, then opened `RESOLVE_BENEATH` in the sandbox: no `..`, absolute symlinks or magic links |
| Survive its supervisor | `PR_SET_PDEATHSIG` on init and job; init kills everything when the job exits |

## What is *not* covered

- **Kernel vulnerabilities.** The job shares the host kernel. The allow-list shrinks the reachable surface but can't remove it. For protection against kernel exploits, run worker pods inside a VM boundary such as Kata Containers or Firecracker (`runtimeClassName: kata`). minibox then works as the inner layer.
- **The worker's uid.** Inside the sandbox the job's uid maps to the worker's unprivileged uid. A full escape of every layer would land as that uid, with access to `DATA_DIR`. Put workers in their own pods with nothing else mounted, and keep `automountServiceAccountToken: false`.
- **Side channels.** Timing, cache and speculative-execution attacks between jobs on the same machine are not addressed. Use dedicated nodes for tenants who must not share hardware.
- **Results are attacker-controlled.** stdout, `result.json` and output files come from the job. Treat them as data, never as instructions, especially before feeding them to an LLM.
- **Profile contents are not secret from scripts.** Read-only mounts protect the integrity of libraries and datasets, not their secrecy: a script can read and print everything its profile mounts. Restricted profiles control *who may run* with them. Don't put credentials or code that callers must never see into a profile.
- **Job ids are bearer capabilities, except for restricted profiles.** Any accepted key that knows a job id can read its status and files, as in v1. Jobs of restricted profiles are visible only to the submitting key and the profile's allowed keys; anyone else gets the same `404` as for an unknown id ([api.md](api.md#who-can-read-a-job)). There is no per-key ownership of ordinary jobs.
- **Availability within limits.** A job can use its full CPU, memory and time budget. Size `WORKER_SLOTS` and the container limits accordingly.
- **`DATA_DIR` and the API.** The queue, job status and results live in `DATA_DIR`. Anything that can write to it (outside the sandbox) can queue jobs or change results, so mount it only into the API and workers. Jobs themselves can't reach it: their view holds only their own inputs, code and scratch space. Static API keys must be kept secret and the API put behind TLS.

## Supervisor attack surface

The supervisor, outside the sandbox, handles attacker-influenced data in three places:
1. Reading path strings from the job's memory: bounded to 4 KiB and validated as one copy.
2. Answering opens on the job's behalf.
3. Copying `/work` out.

All three use `openat2` with `RESOLVE_IN_ROOT` / `RESOLVE_NO_SYMLINKS` against handles into the sandbox, never path strings resolved in the host's view. The supervisor checks notification IDs (`SECCOMP_IOCTL_NOTIF_ID_VALID`) after opening per-process handles, so recycled PIDs can't redirect it.
