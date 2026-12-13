//! minibox: a layered Linux sandbox for running untrusted code over data files.
//!
//! A job runs behind several independent layers, so an escape needs a bug in
//! every one of them:
//!
//! 1. **Namespaces**: user, mount, PID, network (empty), IPC, UTS, cgroup.
//! 2. **Private root**: read-only runtime, the job's inputs, size-capped
//!    writable `/work` and `/tmp`; the host root is unmounted.
//! 3. **No privileges**: all capabilities dropped, securebits locked,
//!    `no_new_privs`, resource limits.
//! 4. **Landlock**: kernel allow-list of file access, no TCP, no signals or
//!    abstract sockets outside the sandbox.
//! 5. **seccomp allow-list**: everything not explicitly needed fails.
//! 6. **Sentry**: file opens are emulated by the supervisor (gVisor style),
//!    checked against a policy and resolved with `RESOLVE_IN_ROOT`.
//! 7. **Lifetime**: wall-clock timeout kills the whole PID namespace; output
//!    is capped.
//!
//! Entry point: [`run`]. It forks, so call it from a single-threaded process
//! (the `minibox` CLI is the intended caller).

pub mod config;
pub mod landlock;
pub mod report;
pub mod seccomp;

mod mounts;
mod privs;
mod run;
mod sentry;
mod sys;

pub use config::{valid_name, Bind, Config, Layer, Limits, Source};
pub use report::{Layers, OutputFile, Report, Status};
pub use run::run;
