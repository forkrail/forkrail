//! A server's own log store: what the routers and builds write, and what the dashboard and the CLI
//! ask of it, in ClickHouse's own protocol and SQL, so the same code talks to either
//! (deploy/aws/clickhouse/schema.sql is the schema of both).
//!
//! It keeps rows by column in files of their own order (`segment.rs`, `store.rs`) and answers from
//! them a block at a time (`plan.rs`). It has the SQL that is asked, not all there is: what it
//! doesn't know it says.

mod aggs;
mod funcs;
mod http;
mod insert;
mod pack;
mod plan;
mod print;
mod schema;
mod segment;
mod sketch;
mod sql;
mod store;
mod types;

pub use http::{Config, Logs, User, Writes};
pub use store::Limits;

/// The tables, as ClickHouse is set up with them.
pub const SCHEMA: &str = include_str!("../../../deploy/aws/clickhouse/schema.sql");
