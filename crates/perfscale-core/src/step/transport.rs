//! Protocol-neutral transport primitives shared by raw sockets and HTTP.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde_json::Value;

use super::actions::{err, ActionOutput};
use super::context::Context;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TransportProtocol {
    Tcp,
    Udp,
    Http1,
    Http2,
    Http2Prior,
}

impl TransportProtocol {
    pub(crate) fn from_http_params(params: &Value) -> Result<Self, String> {
        match params["version"].as_str().unwrap_or("http1") {
            "http1" | "http1.1" => Ok(Self::Http1),
            "http2" => Ok(Self::Http2),
            "http2-prior" | "http2-prior-knowledge" => Ok(Self::Http2Prior),
            other => Err(format!(
                "invalid HTTP version '{other}' — expected http1, http2, or http2-prior"
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Http1 => "HTTP/1.1",
            Self::Http2 | Self::Http2Prior => "HTTP/2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionScope {
    Iteration,
    Vu,
}

impl ConnectionScope {
    pub(crate) fn from_params(params: &Value) -> Result<Self, String> {
        match params["scope"].as_str().unwrap_or("iteration") {
            "iteration" => Ok(Self::Iteration),
            "vu" => Ok(Self::Vu),
            other => Err(format!(
                "invalid scope '{other}' — expected iteration or vu"
            )),
        }
    }

    pub(crate) fn is_vu(self) -> bool {
        self == Self::Vu
    }
}

pub(crate) struct TransportTarget {
    pub protocol: TransportProtocol,
    pub address: String,
    pub timeout_ms: u64,
    pub scope: ConnectionScope,
    pub fingerprint: u64,
}

impl TransportTarget {
    pub(crate) fn from_params(params: &Value, protocol: TransportProtocol) -> Result<Self, String> {
        let address = resolve_address(params)?;
        let scope = ConnectionScope::from_params(params)?;
        let mut hasher = DefaultHasher::new();
        protocol.hash(&mut hasher);
        address.hash(&mut hasher);
        Ok(Self {
            protocol,
            address,
            timeout_ms: params["timeout"].as_u64().unwrap_or(10_000),
            scope,
            fingerprint: hasher.finish(),
        })
    }
}

pub(crate) fn resolve_address(params: &Value) -> Result<String, String> {
    if let Some(addr) = params["address"].as_str() {
        return Ok(addr.to_string());
    }
    let host = params["host"]
        .as_str()
        .ok_or_else(|| "'host' (with 'port') or 'address' is required".to_string())?;
    let port = params["port"]
        .as_u64()
        .ok_or_else(|| "'port' is required (a number)".to_string())?;
    Ok(format!("{host}:{port}"))
}

pub(crate) fn resolve_payload(
    params: &Value,
    step_name: &str,
    ctx: &Context,
) -> Result<Option<Vec<u8>>, ActionOutput> {
    let text = params["send"].as_str();
    let b64 = params["send_base64"].as_str();
    match (text, b64) {
        (Some(_), Some(_)) => Err(err(
            step_name,
            "'send' and 'send_base64' are mutually exclusive",
        )),
        (Some(s), None) => match ctx.token_expander().expand(s) {
            Ok(expanded) => Ok(Some(expanded.into_bytes())),
            Err(msg) => Err(err(step_name, &msg)),
        },
        (None, Some(b)) => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(b) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) => Err(err(
                    step_name,
                    &format!("invalid base64 in 'send_base64': {e}"),
                )),
            }
        }
        (None, None) => Ok(None),
    }
}
