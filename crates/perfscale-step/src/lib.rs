//! Engine-independent step output contracts.
//!
//! Runtime context and dispatch stay in the engine. This crate lets native,
//! WASM and proprietary steps share output, logging and metric construction.

use perfscale_metrics::{MetricBatch, TimingSample};
use serde_json::{json, Value};

/// Backward-compatible name for the request timing carried by a step.
pub type HttpSample = TimingSample;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogTag {
    Out,
    Err,
    Sys,
    User,
}

/// Result of one action invocation.
#[derive(Debug, Clone)]
pub struct ActionOutput {
    pub value: Value,
    pub logs: Vec<(LogTag, String)>,
    pub success: bool,
    pub http_sample: Option<HttpSample>,
}

impl ActionOutput {
    pub fn success(value: Value) -> Self {
        Self {
            value,
            logs: Vec::new(),
            success: true,
            http_sample: None,
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            value: json!({"error": message}),
            logs: vec![(LogTag::Err, message)],
            success: false,
            http_sample: None,
        }
    }

    /// Typed view of the reserved `value.metrics` object plus the request
    /// timing. Existing JSON output remains the compatibility boundary.
    pub fn metrics(&self) -> MetricBatch {
        let mut batch = self
            .value
            .get("metrics")
            .and_then(Value::as_object)
            .map(MetricBatch::from_json)
            .unwrap_or_default();
        if let Some(sample) = self.http_sample {
            let timing = MetricBatch::default()
                .sample("http_req_duration", sample.duration_ms)
                .rate("http_req_failed", sample.failed)
                .counter("http_reqs", 1.0);
            merge_batches(&mut batch, timing);
        }
        batch
    }
}

fn merge_batches(target: &mut MetricBatch, extra: MetricBatch) {
    let merged = target.to_json();
    let extra = extra.to_json();
    let mut object = merged;
    object.extend(extra);
    *target = MetricBatch::from_json(&object);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_combines_custom_and_request_metrics() {
        let output = ActionOutput {
            value: json!({"metrics": {"grpc_messages": 2}}),
            logs: Vec::new(),
            success: true,
            http_sample: Some(HttpSample {
                duration_ms: 2.5,
                status: 200,
                failed: false,
            }),
        };
        assert_eq!(
            output.metrics().to_json(),
            json!({
                "grpc_messages": 2.0,
                "http_req_duration": [2.5],
                "http_req_failed": 0.0,
                "http_reqs": 1.0
            })
            .as_object()
            .unwrap()
            .clone()
        );
    }
}
