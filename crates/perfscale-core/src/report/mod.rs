//! Metrics reporting (`report:` run-config block): during-run streaming to
//! pluggable reporters and end-of-run report documents.
//!
//! # Overview
//!
//! While a run is in progress the native engine can emit a cumulative
//! [`MetricSnapshot`](stream::MetricSnapshot) of every metric family every
//! `interval_ms` over an optional channel (`run_native`'s `metrics_tx`).
//! Streaming reporters (issue #12) — [`serve`] (`std/report/serve@v1`, the
//! historical `report.url` path), [`prometheus_rw`]
//! (`std/report/prometheus-rw@v1`) and [`otel`] (`std/report/otel@v1`) —
//! fan out from that one pump, each with its own bounded drop-oldest queue,
//! batching, retry and final flush ([`delivery`]). A slow backend can never
//! block the VU loop or another reporter.
//!
//! Off by default: with no streaming reporter configured the engine spawns
//! no task and no channel traffic exists — the zero-overhead path.

pub mod cpu;
pub mod delivery;
pub mod html;
pub mod lifecycle;
// OTLP over gRPC (tonic) — native only.
#[cfg(feature = "wasm-libs")]
pub mod lifecycle_wasm;
#[cfg(not(target_arch = "wasm32"))]
pub mod otel;
pub mod prometheus_rw;
pub mod reporters;
pub mod serve;
pub mod stream;
pub mod v1;
/// WASM end-of-run reporters — requires the `wasm-libs` feature (the CLI
/// enables it unconditionally).
#[cfg(feature = "wasm-libs")]
pub mod wasm;

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use reporters::{
    reporter_kind, resolve_env_refs, validate_labels, validate_reporters, wasm_reporter_module,
    ReporterCapabilities, ReporterConfig, ReporterKind, ReporterWith, RetryConfig,
    DEFAULT_MAX_SERIES,
};
pub use serve::{Auth, DuringRunShipper};
pub use stream::{snapshot_to_samples, MetricSnapshot, Sample, SeriesSnapshot};

/// Minimum snapshot/flush interval — below ~100ms the sampler and shipper
/// would spend the run servicing timers instead of letting the VUs work.
pub const MIN_INTERVAL_MS: u64 = 100;

/// Metrics reporting for a run (`report:` block).
///
/// `url` selects the target (a `perfscale serve` or controlplane base URL);
/// it is `Option` here because the embedding config file keeps `url` in its
/// own `report:` section and the caller (CLI, agent) may also supply it via
/// a flag — the resolved URL wins and is what the shipper POSTs to.
///
/// Unknown keys are rejected (`deny_unknown_fields`) — on the agent wire a
/// typo'd key must fail instead of silently reverting the block to defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportRunConfig {
    /// Base URL of the report target, e.g. `http://localhost:7999`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// Stream metric snapshots during the run (batched POSTs), not just the
    /// summary at the end. Off by default.
    #[serde(default)]
    pub during_run: bool,

    /// Snapshot/flush interval in milliseconds (default 5000, clamped to
    /// ≥ [`MIN_INTERVAL_MS`](crate::report::MIN_INTERVAL_MS) at use).
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,

    /// Flush a batch once it holds this many samples, even between ticks
    /// (default 500).
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,

    /// CPU gate: while the host's busy CPU% is at or above this value the
    /// shipper holds pending batches (no POSTs) and defers incoming
    /// snapshots — queued, shipped in order once the gate opens. `0.0`
    /// disables the gate. Off-Linux (no reading) the gate is inert.
    #[serde(default = "default_max_cpu_percent")]
    pub max_cpu_percent: f64,

    /// Bounded queue depth for the legacy serve streaming path: snapshots
    /// and sealed batches awaiting delivery. Overflow drops the OLDEST entry
    /// and increments `perfscale_report_dropped_snapshots_total` — values
    /// are cumulative, so the next snapshot restores them (default 24).
    #[serde(default = "default_max_pending")]
    pub max_pending: usize,

    /// End-of-run reporters (`report.reporters`, issue #9): each entry
    /// renders the canonical `report@v1` document and delivers it to a file
    /// or an HTTP endpoint. Empty — the default — produces no report.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reporters: Vec<reporters::ReporterConfig>,

    /// User labels stamped on the report's run identity (`report.labels`).
    /// Values support `${{ env.* }}` interpolation, resolved at run time.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub labels: serde_json::Map<String, serde_json::Value>,
}

pub(crate) fn default_interval_ms() -> u64 {
    5000
}

pub(crate) fn default_batch_size() -> usize {
    500
}

pub(crate) fn default_max_cpu_percent() -> f64 {
    90.0
}

pub(crate) fn default_max_pending() -> usize {
    24
}

impl Default for ReportRunConfig {
    fn default() -> Self {
        Self {
            url: None,
            during_run: false,
            interval_ms: default_interval_ms(),
            batch_size: default_batch_size(),
            max_cpu_percent: default_max_cpu_percent(),
            max_pending: default_max_pending(),
            reporters: Vec::new(),
            labels: serde_json::Map::new(),
        }
    }
}

impl ReportRunConfig {
    /// Snapshot/flush interval, clamped to [`MIN_INTERVAL_MS`].
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms.max(MIN_INTERVAL_MS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_empty_block_with_all_defaults() {
        let cfg: ReportRunConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg, ReportRunConfig::default());
        assert!(!cfg.during_run);
        assert_eq!(cfg.interval_ms, 5000);
        assert_eq!(cfg.batch_size, 500);
        assert_eq!(cfg.max_cpu_percent, 90.0);
        assert_eq!(cfg.max_pending, 24);
        assert!(cfg.url.is_none());
    }

    #[test]
    fn interval_is_clamped_to_the_minimum() {
        let cfg = ReportRunConfig {
            interval_ms: 5,
            ..ReportRunConfig::default()
        };
        assert_eq!(cfg.interval(), Duration::from_millis(100));
        let cfg = ReportRunConfig::default();
        assert_eq!(cfg.interval(), Duration::from_millis(5000));
    }
}
