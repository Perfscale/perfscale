//! wasm32 stand-in for `step::http_fast`: the native HTTP/1.1 fast path
//! writes to raw TCP sockets, which a wasm host does not expose. `enabled()`
//! is always false, so `std/http@v1` takes the reqwest (fetch) path and the
//! remaining items only keep the shared call sites compiling.
#![allow(dead_code)]

use std::time::Duration;

use super::http::{BodyKind, HttpOutcome};

/// Fast-path failure (never produced on wasm32).
#[derive(Debug)]
pub enum FastError {
    Io(String),
    Timeout,
    BodyTooLarge { limit: u64, status: u16 },
}

pub(crate) enum Exchange {
    Done(HttpOutcome),
    Redirect { status: u16, location: String },
}

pub(crate) type ConnPool = ();

pub(crate) struct Request<'a> {
    pub method: &'a str,
    pub url: &'a reqwest::Url,
    pub headers: &'a [(String, String)],
    pub body: Option<(&'static str, &'a [u8])>,
    pub timeout: Duration,
    pub insecure: bool,
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub timeout: Duration,
    pub method: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadOpts {
    pub max_body_bytes: u64,
    pub body_kind: BodyKind,
}

pub(crate) fn enabled() -> bool {
    false
}

pub(crate) fn eligible(_url: &reqwest::Url) -> bool {
    false
}

pub(crate) fn shard_pool(_shard: usize) -> &'static ConnPool {
    &()
}

pub(crate) fn prepare(req: &Request<'_>) -> Prepared {
    Prepared {
        timeout: req.timeout,
        method: req.method.to_string(),
        url: req.url.to_string(),
    }
}

pub(crate) fn cached(_epoch: u64, _step_key: usize) -> Option<std::sync::Arc<Prepared>> {
    None
}

pub(crate) fn remember(_epoch: u64, _step_key: usize, _p: std::sync::Arc<Prepared>) {}

pub(crate) async fn exchange(
    _pool: &ConnPool,
    _p: &Prepared,
    _opts: ReadOpts,
) -> (f64, Result<Exchange, FastError>) {
    (
        0.0,
        Err(FastError::Io(
            "the HTTP fast path is not available in the wasm build".into(),
        )),
    )
}
