# Security policy

minibox runs hostile code, so sandbox escapes are the bugs we most want to hear about.

## Reporting

Please **do not open a public issue** for a vulnerability. Report it privately through
GitHub: **Security → Report a vulnerability** on this repository.

Useful details:
- the job code (or a minimal reproduction) and how it was run (CLI flags or API request);
- the kernel version, architecture and container runtime (`minibox check` output helps);
- which layers were active, and what the code could reach that it shouldn't.

## Scope

In scope: anything that breaks a guarantee in [docs/threat-model.md](docs/threat-model.md), for example:
- reading or writing host files, other jobs' data or the worker's environment;
- reaching the network, or seeing or signalling processes outside the sandbox;
- outliving the timeout, or escaping resource limits in a way that harms other jobs;
- bugs in the API (auth bypass, path traversal, reading other jobs' results).

Out of scope (documented limits): Linux kernel vulnerabilities themselves (run workers under
Kata/Firecracker for that layer), hardware side channels, and a job using its full allotted
CPU, memory or time.
