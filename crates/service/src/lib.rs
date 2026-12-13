//! boxd: an HTTP API and queue workers that run untrusted Python, SQL or
//! shell jobs over Parquet files, each inside a fresh minibox sandbox.
//!
//! ```text
//! client -> api (stateless, N replicas) -> Redis queue -> workers (M replicas) -> minibox
//!                \-> shared DATA_DIR (uploads, job dirs) <-/
//! ```

pub mod api;
pub mod model;
pub mod queue;
pub mod sandbox;
pub mod settings;
pub mod store;
pub mod worker;
