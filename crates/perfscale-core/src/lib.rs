//! perfscale-core — generic load-testing engine.
//!
//! Three ways to run a load test, unified behind [`runner::execute`]:
//! - `k6` — shells out to an existing `k6` installation
//! - `locust` — shells out to an existing `locust` installation
//! - native steps — pure-Rust step engine (`std/http`, `std/check`, `std/sleep`, `std/log`)
//!
//! Test/config files are plain YAML, deserialized straight into [`step::TestDef`]
//! and [`yaml::ConfigFile`] via `serde`.

pub mod generate;
pub mod gpu;
pub mod import;
pub mod inputs;
// Schema introspection of gRPC/ws/db targets — native only.
#[cfg(not(target_arch = "wasm32"))]
pub mod introspect;
pub mod library;
pub mod lint;
pub(crate) mod log_mask;
pub mod metrics;
pub mod models;
pub mod pro;
pub mod report;
pub mod rt;
pub mod runner;
pub mod schema;
pub mod step;
pub mod summary;
pub mod yaml;

// Re-exported so downstream pro action crates can name the extension
// registry types reached via `Context::extensions` without a direct
// dependency on perfscale-connection.
pub use perfscale_connection as connection;

/// Test-support gRPC echo server (proto/echo.proto via build.rs).
#[cfg(test)]
pub(crate) mod testsupport;
