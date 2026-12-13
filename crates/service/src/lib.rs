//! boxd: an HTTP API and queue workers that run untrusted Python, SQL or
//! shell jobs over Parquet files, each inside a fresh minibox sandbox.
//!
//! ```text
//! client -> api (stateless, N replicas) --> shared DATA_DIR <-- workers (M replicas) -> minibox
//!                                       (uploads, jobs, queue)
//! ```
//!
//! There is no other component: the queue lives in DATA_DIR too.

pub mod api;
pub mod cli_run;
pub mod exec;
pub mod fslock;
pub mod model;
pub mod profiles;
pub mod queue;
pub mod sandbox;
pub mod settings;
pub mod store;
pub mod worker;
