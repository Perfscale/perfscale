//! Shared metric contracts for steps, transports and exporters.
//!
//! This crate owns metric construction and aggregate wire types. It does not
//! depend on the engine, a runtime or a transport implementation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

/// How a declared metric is accumulated and rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Counter,
    Gauge,
    Histogram,
    Rate,
}

impl MetricKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
            Self::Rate => "rate",
        }
    }
}

/// Static catalog entry owned by the step or transport that emits the metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricDef {
    pub name: &'static str,
    pub kind: MetricKind,
    pub unit: &'static str,
    pub description: &'static str,
}

/// One metric value in the engine's existing JSON representation.
#[derive(Debug, Clone, PartialEq)]
pub enum MetricValue {
    Scalar(f64),
    Samples(Vec<f64>),
}

impl MetricValue {
    pub fn is_samples(&self) -> bool {
        matches!(self, Self::Samples(_))
    }

    fn into_json(self) -> Option<Value> {
        match self {
            Self::Scalar(value) => Number::from_f64(value).map(Value::Number),
            Self::Samples(values) => values
                .into_iter()
                .map(|value| Number::from_f64(value).map(Value::Number))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array),
        }
    }
}

/// Metrics produced by one step invocation or transport observation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricBatch {
    pub labels: BTreeMap<String, String>,
    values: BTreeMap<String, MetricValue>,
}

impl MetricBatch {
    pub fn with_label(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.insert(name.into(), value.into());
        self
    }

    pub fn counter(mut self, name: impl Into<String>, value: f64) -> Self {
        self.values.insert(name.into(), MetricValue::Scalar(value));
        self
    }

    pub fn gauge(self, name: impl Into<String>, value: f64) -> Self {
        self.counter(name, value)
    }

    pub fn rate(self, name: impl Into<String>, failed: bool) -> Self {
        self.counter(name, u8::from(failed) as f64)
    }

    pub fn sample(mut self, name: impl Into<String>, value: f64) -> Self {
        if let MetricValue::Samples(samples) = self
            .values
            .entry(name.into())
            .or_insert_with(|| MetricValue::Samples(Vec::new()))
        {
            samples.push(value);
        }
        self
    }

    pub fn extend(&mut self, other: Self) {
        self.labels.extend(other.labels);
        self.values.extend(other.values);
    }

    pub fn values(&self) -> &BTreeMap<String, MetricValue> {
        &self.values
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Convert a step's reserved `metrics` object. Non-numeric entries retain
    /// the engine's historical behavior and are ignored.
    pub fn from_json(object: &Map<String, Value>) -> Self {
        let mut batch = Self::default();
        for (name, value) in object {
            let metric = match value {
                Value::Number(number) => number.as_f64().map(MetricValue::Scalar),
                Value::Array(values) => Some(MetricValue::Samples(
                    values.iter().filter_map(Value::as_f64).collect(),
                )),
                _ => None,
            };
            if let Some(metric) = metric {
                batch.values.insert(name.clone(), metric);
            }
        }
        batch
    }

    pub fn to_json(&self) -> Map<String, Value> {
        self.values
            .iter()
            .filter_map(|(name, value)| {
                value.clone().into_json().map(|value| (name.clone(), value))
            })
            .collect()
    }
}

/// A completed request-like operation, independent of its protocol.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimingSample {
    pub duration_ms: f64,
    pub status: u16,
    pub failed: bool,
}

/// Aggregate metric kinds used by snapshots and threshold evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AggregateKind {
    Sample,
    Counter,
    Rate,
}

/// Precomputed cumulative aggregates for one metric.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetricAgg {
    pub kind: AggregateKind,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub count: f64,
    pub rate: f64,
}

impl MetricAgg {
    pub fn sample(histogram: &hdrhistogram::Histogram<u64>) -> Self {
        let percentile = |quantile| histogram.value_at_quantile(quantile) as f64 / 1000.0;
        Self {
            kind: AggregateKind::Sample,
            avg: histogram.mean() / 1000.0,
            min: histogram.min() as f64 / 1000.0,
            max: histogram.max() as f64 / 1000.0,
            p50: percentile(0.50),
            p90: percentile(0.90),
            p95: percentile(0.95),
            p99: percentile(0.99),
            count: histogram.len() as f64,
            rate: 0.0,
        }
    }

    pub fn counter(value: f64) -> Self {
        Self {
            kind: AggregateKind::Counter,
            count: value,
            ..Self::zero(AggregateKind::Counter)
        }
    }

    pub fn rate(total: u64, failed: u64) -> Self {
        Self {
            kind: AggregateKind::Rate,
            count: total as f64,
            rate: if total == 0 {
                0.0
            } else {
                failed as f64 / total as f64
            },
            ..Self::zero(AggregateKind::Rate)
        }
    }

    fn zero(kind: AggregateKind) -> Self {
        Self {
            kind,
            avg: 0.0,
            min: 0.0,
            max: 0.0,
            p50: 0.0,
            p90: 0.0,
            p95: 0.0,
            p99: 0.0,
            count: 0.0,
            rate: 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_builds_metrics_without_an_engine() {
        let batch = MetricBatch::default()
            .with_label("protocol", "tcp")
            .sample("tcp_exchange_duration", 1.25)
            .sample("tcp_exchange_duration", 2.5)
            .counter("tcp_bytes_sent", 128.0)
            .rate("tcp_exchange_failed", false);
        let json = batch.to_json();
        assert_eq!(
            json["tcp_exchange_duration"],
            serde_json::json!([1.25, 2.5])
        );
        assert_eq!(json["tcp_bytes_sent"], 128.0);
        assert_eq!(json["tcp_exchange_failed"], 0.0);
        assert_eq!(batch.labels["protocol"], "tcp");
        assert_eq!(MetricBatch::from_json(&json), {
            let mut expected = batch;
            expected.labels.clear();
            expected
        });
    }

    #[test]
    fn aggregate_rate_handles_an_empty_run() {
        assert_eq!(MetricAgg::rate(0, 0).rate, 0.0);
        assert_eq!(MetricAgg::rate(4, 1).rate, 0.25);
    }
}
