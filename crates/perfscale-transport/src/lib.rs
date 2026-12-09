//! Protocol-neutral transport identity, pooling and measurement contracts.
//!
//! Variants describe protocol identity only; their presence does not imply an
//! implementation is enabled. Concrete drivers remain independent and convert
//! their results into [`TransportObservation`].

use perfscale_metrics::{MetricBatch, TimingSample};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportProtocol {
    Tcp,
    Udp,
    Http1,
    Http2,
    Http2Prior,
    Http3,
    Grpc,
    WebSocket,
    WebRtc,
    Sql,
    SignalR,
    Mqtt,
    Kafka,
    Redis,
    Fix,
}

impl TransportProtocol {
    pub fn from_http_params(params: &Value) -> Result<Self, String> {
        match params["version"].as_str().unwrap_or("http1") {
            "http1" | "http1.1" => Ok(Self::Http1),
            "http2" => Ok(Self::Http2),
            "http2-prior" | "http2-prior-knowledge" => Ok(Self::Http2Prior),
            "http3" if cfg!(target_arch = "wasm32") => {
                Err("HTTP/3 is not available in the wasm build".to_string())
            }
            "http3" => Ok(Self::Http3),
            other => Err(format!(
                "invalid HTTP version '{other}' — expected http1, http2, http2-prior, or http3"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Http1 => "HTTP/1.1",
            Self::Http2 | Self::Http2Prior => "HTTP/2",
            Self::Http3 => "HTTP/3",
            Self::Grpc => "gRPC",
            Self::WebSocket => "WebSocket",
            Self::WebRtc => "WebRTC",
            Self::Sql => "SQL",
            Self::SignalR => "SignalR",
            Self::Mqtt => "MQTT",
            Self::Kafka => "Kafka",
            Self::Redis => "Redis",
            Self::Fix => "FIX",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Http1 => "http1",
            Self::Http2 | Self::Http2Prior => "http2",
            Self::Http3 => "http3",
            Self::Grpc => "grpc",
            Self::WebSocket => "websocket",
            Self::WebRtc => "webrtc",
            Self::Sql => "sql",
            Self::SignalR => "signalr",
            Self::Mqtt => "mqtt",
            Self::Kafka => "kafka",
            Self::Redis => "redis",
            Self::Fix => "fix",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionScope {
    Iteration,
    Vu,
}

impl ConnectionScope {
    pub fn from_params(params: &Value) -> Result<Self, String> {
        match params["scope"].as_str().unwrap_or("iteration") {
            "iteration" => Ok(Self::Iteration),
            "vu" => Ok(Self::Vu),
            other => Err(format!(
                "invalid scope '{other}' — expected iteration or vu"
            )),
        }
    }

    pub fn is_vu(self) -> bool {
        self == Self::Vu
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportTarget {
    pub protocol: TransportProtocol,
    pub address: String,
    pub timeout_ms: u64,
    pub scope: ConnectionScope,
    pub fingerprint: u64,
}

impl TransportTarget {
    pub fn from_params(params: &Value, protocol: TransportProtocol) -> Result<Self, String> {
        let address = resolve_address(params)?;
        let scope = ConnectionScope::from_params(params)?;
        let mut fingerprint = 0xcbf29ce484222325_u64 ^ protocol as u64;
        for byte in address.bytes() {
            fingerprint ^= u64::from(byte);
            fingerprint = fingerprint.wrapping_mul(0x100000001b3);
        }
        Ok(Self {
            protocol,
            address,
            timeout_ms: params["timeout"].as_u64().unwrap_or(10_000),
            scope,
            fingerprint,
        })
    }
}

pub fn resolve_address(params: &Value) -> Result<String, String> {
    if let Some(address) = params["address"].as_str() {
        return Ok(address.to_string());
    }
    let host = params["host"]
        .as_str()
        .ok_or_else(|| "'host' (with 'port') or 'address' is required".to_string())?;
    let port = params["port"]
        .as_u64()
        .ok_or_else(|| "'port' is required (a number)".to_string())?;
    Ok(format!("{host}:{port}"))
}

/// Measurements a driver can report without knowing the run's metrics store.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportObservation {
    pub protocol: TransportProtocol,
    pub duration_ms: f64,
    pub status: u16,
    pub failed: bool,
    pub bytes_sent: Option<u64>,
    pub bytes_received: Option<u64>,
}

impl TransportObservation {
    pub fn new(protocol: TransportProtocol, duration_ms: f64, failed: bool) -> Self {
        Self {
            protocol,
            duration_ms,
            status: 0,
            failed,
            bytes_sent: None,
            bytes_received: None,
        }
    }

    pub fn timing(self) -> TimingSample {
        TimingSample {
            duration_ms: self.duration_ms,
            status: self.status,
            failed: self.failed,
        }
    }

    /// Build conventional `<family>_duration`, `<family>_failed` and optional
    /// byte counters. The caller chooses the public metric family name.
    pub fn metrics(self, family: &str) -> MetricBatch {
        let mut batch = MetricBatch::default()
            .with_label("protocol", self.protocol.label())
            .sample(format!("{family}_duration"), self.duration_ms)
            .rate(format!("{family}_failed"), self.failed);
        if let Some(bytes) = self.bytes_sent {
            batch = batch.counter(format!("{family}_bytes_sent"), bytes as f64);
        }
        if let Some(bytes) = self.bytes_received {
            batch = batch.counter(format!("{family}_bytes_received"), bytes as f64);
        }
        batch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_exposes_step_timing_and_protocol_metrics() {
        let observation = TransportObservation {
            bytes_sent: Some(64),
            bytes_received: Some(128),
            ..TransportObservation::new(TransportProtocol::Tcp, 1.5, false)
        };
        assert_eq!(observation.timing().duration_ms, 1.5);
        let metrics = observation.metrics("tcp_exchange");
        assert_eq!(metrics.labels["protocol"], "tcp");
        assert_eq!(
            metrics.to_json(),
            serde_json::json!({
                "tcp_exchange_duration": [1.5],
                "tcp_exchange_failed": 0.0,
                "tcp_exchange_bytes_sent": 64.0,
                "tcp_exchange_bytes_received": 128.0
            })
            .as_object()
            .unwrap()
            .clone()
        );
    }

    #[test]
    fn protocol_identity_does_not_share_tcp_and_udp_targets() {
        let params = serde_json::json!({"address": "127.0.0.1:9000", "scope": "vu"});
        let tcp = TransportTarget::from_params(&params, TransportProtocol::Tcp).unwrap();
        let udp = TransportTarget::from_params(&params, TransportProtocol::Udp).unwrap();
        assert_ne!(tcp.fingerprint, udp.fingerprint);
        assert_eq!(tcp.scope, ConnectionScope::Vu);
    }
}
