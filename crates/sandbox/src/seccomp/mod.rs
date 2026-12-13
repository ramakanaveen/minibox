//! The seccomp layer: an allow-list filter, with file opens routed to the
//! supervisor (see `sentry.rs`).

pub mod filter;
pub mod table;
