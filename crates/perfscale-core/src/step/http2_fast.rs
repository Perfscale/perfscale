//! Native HTTP/2 fast path for `std/http@v1` (`version: http2` and
//! `version: http2-prior`).
//!
//! Through reqwest an HTTP/2 request pays the same layers as HTTP/1.1 did
//! before [`super::http_fast`] (a channel hop to hyper's connection task,
//! the tower retry / redirect / decompression / timeout stack, URI
//! re-stringification), and the shard's single `reqwest::Client` multiplexes
//! every VU of the shard onto one HTTP/2 connection: with one shard per core,
//! ten VUs share about four connections. Dedicated HTTP/2 generators (h2load,
//! oha) open one connection per virtual client, and so do real users.
//!
//! This module talks to the `h2` crate directly:
//!
//! - **one connection per VU and origin** — the VU is the client, as it is
//!   for a browser; the connection lives in its shard's pool (one shard is
//!   one thread under the thread-per-core executor, so the lock is
//!   uncontended) and closes when the VU exits
//!   ([`drop_vu`], called with the `pool: dedicated` drain);
//! - `http2` negotiates ALPN `h2` over rustls (ring, webpki roots — reqwest's
//!   TLS stack); a server that answers ALPN with anything else is remembered
//!   and served by reqwest from then on, which keeps reqwest's HTTP/1.1
//!   fallback; `http2-prior` speaks cleartext prior knowledge;
//! - the request carries the headers reqwest sends (`accept: */*`,
//!   `accept-encoding: gzip` unless set, `content-type` and
//!   `content-length` for bodies); `:authority` replaces `host`;
//! - response bodies are read frame by frame with flow-control capacity
//!   released as they arrive; lean output keeps nothing, and the response is
//!   finished by [`super::http_fast::outcome`] — the same gzip, header-join
//!   and body-decoding rules as the HTTP/1.1 fast path;
//! - a connection that failed before the response head (GOAWAY, reset,
//!   closed while idle) is replaced and the request retried once, like the
//!   HTTP/1.1 fast path's stale keep-alive retry;
//! - a 3xx with `Location` is reported to the caller, which continues the
//!   redirect chain through reqwest.
//!
//! `multipart`, `source_ips`, credentials in the URL and `pool: shared` stay
//! on reqwest. `PERFSCALE_HTTP_CLIENT=reqwest` disables this path together
//! with the HTTP/1.1 one.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::net::TcpStream;

use super::http::BodyKind;
use super::http_fast::{Exchange, FastError, ReadOpts};

/// Per-stream receive window. h2's default (64 KiB) stalls a large body on
/// WINDOW_UPDATE round trips; 1 MiB covers typical API responses in one go.
const STREAM_WINDOW: u32 = 1 << 20;
/// Connection-level receive window (shared by the connection's streams).
const CONNECTION_WINDOW: u32 = 4 << 20;

type SendRequest = h2::client::SendRequest<Bytes>;

/// Live connections of one client shard, keyed by `(vu_id, origin)`, plus the
/// origins known to refuse ALPN `h2` (served by reqwest).
#[derive(Default)]
pub(crate) struct Pool {
    conns: HashMap<(u64, String), SendRequest>,
    not_h2: HashSet<String>,
}

fn shard_pool(shard: usize) -> &'static Mutex<Pool> {
    static POOLS: OnceLock<Vec<Mutex<Pool>>> = OnceLock::new();
    let pools = POOLS.get_or_init(|| {
        (0..super::actions::client_shard_count())
            .map(|_| Mutex::default())
            .collect()
    });
    &pools[shard % pools.len()]
}

/// Close every HTTP/2 connection of an exited VU.
pub(crate) fn drop_vu(vu_id: u64) {
    for shard in 0..super::actions::client_shard_count() {
        shard_pool(shard)
            .lock()
            .unwrap()
            .conns
            .retain(|(vu, _), _| *vu != vu_id);
    }
}

/// An HTTP/2 request on the fast path.
pub(crate) struct Request<'a> {
    pub method: &'a str,
    pub url: &'a reqwest::Url,
    /// The step's headers, in order (already expanded).
    pub headers: &'a [(String, String)],
    /// `(content-type, body)`.
    pub body: Option<(&'static str, &'a [u8])>,
    pub timeout: Duration,
    pub insecure: bool,
}

/// The fast path takes `http://` (prior knowledge only) and `https://` URLs
/// without credentials.
pub(crate) fn eligible(url: &reqwest::Url, prior_knowledge: bool) -> bool {
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => prior_knowledge,
        _ => false,
    };
    scheme_ok && url.username().is_empty() && url.password().is_none() && url.host_str().is_some()
}

/// Run one exchange on the VU's connection to the request's origin.
/// `None`: the origin does not speak HTTP/2 over TLS — the caller sends the
/// request through reqwest (which falls back to HTTP/1.1).
pub(crate) async fn exchange(
    shard: usize,
    vu_id: u64,
    req: &Request<'_>,
    opts: ReadOpts,
) -> Option<(f64, Result<Exchange, FastError>)> {
    let origin = origin(req);
    if shard_pool(shard).lock().unwrap().not_h2.contains(&origin) {
        return None;
    }
    let t0 = Instant::now();
    let res = match tokio::time::timeout(
        req.timeout,
        exchange_inner(shard, vu_id, &origin, req, opts),
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return None,
        Err(_) => Err(FastError::Timeout),
    };
    Some((t0.elapsed().as_secs_f64() * 1000.0, res))
}

fn origin(req: &Request<'_>) -> String {
    let host = req.url.host_str().unwrap_or_default();
    let port = req.url.port_or_known_default().unwrap_or(443);
    let mode = match (req.url.scheme(), req.insecure) {
        ("http", _) => "h2c",
        (_, false) => "h2",
        (_, true) => "h2+insecure",
    };
    format!("{mode}://{host}:{port}")
}

async fn exchange_inner(
    shard: usize,
    vu_id: u64,
    origin: &str,
    req: &Request<'_>,
    opts: ReadOpts,
) -> Option<Result<Exchange, FastError>> {
    let key = (vu_id, origin.to_owned());
    let pooled = shard_pool(shard).lock().unwrap().conns.get(&key).cloned();
    let reused = pooled.is_some();
    let send = match pooled {
        Some(s) => s,
        None => match connect(req).await {
            Connected::H2(s) => {
                shard_pool(shard)
                    .lock()
                    .unwrap()
                    .conns
                    .insert(key.clone(), s.clone());
                s
            }
            Connected::NotH2 => {
                shard_pool(shard)
                    .lock()
                    .unwrap()
                    .not_h2
                    .insert(origin.to_owned());
                return None;
            }
            Connected::Failed(e) => return Some(Err(e)),
        },
    };
    let mut attempt = round_trip(send, req, opts).await;
    if reused && matches!(attempt, Err(RoundTripError::Stale(_))) {
        shard_pool(shard).lock().unwrap().conns.remove(&key);
        let fresh = match connect(req).await {
            Connected::H2(s) => s,
            Connected::NotH2 => {
                shard_pool(shard)
                    .lock()
                    .unwrap()
                    .not_h2
                    .insert(origin.to_owned());
                return None;
            }
            Connected::Failed(e) => return Some(Err(e)),
        };
        shard_pool(shard)
            .lock()
            .unwrap()
            .conns
            .insert(key.clone(), fresh.clone());
        attempt = round_trip(fresh, req, opts).await;
    }
    Some(match attempt {
        Ok(ex) => Ok(ex),
        Err(RoundTripError::Stale(e)) | Err(RoundTripError::Fatal(e)) => {
            // A broken connection must not be handed to the next request.
            shard_pool(shard).lock().unwrap().conns.remove(&key);
            Err(e)
        }
    })
}

enum Connected {
    H2(SendRequest),
    NotH2,
    Failed(FastError),
}

/// rustls client configs with ALPN `h2` then `http/1.1`: `[verified,
/// insecure]` — offering both lets an HTTP/1.1-only server pick `http/1.1`
/// instead of failing the handshake, which is how [`Connected::NotH2`]
/// is detected.
fn tls_config(insecure: bool) -> Result<Arc<rustls::ClientConfig>, FastError> {
    static CONFIGS: OnceLock<Result<[Arc<rustls::ClientConfig>; 2], String>> = OnceLock::new();
    let configs = CONFIGS.get_or_init(|| {
        let alpn = |mut c: rustls::ClientConfig| {
            c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Arc::new(c)
        };
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let verified = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let insecure = super::ws::no_verify_tls_config()?;
        Ok([alpn(verified), alpn(insecure)])
    });
    match configs {
        Ok(c) => Ok(Arc::clone(&c[insecure as usize])),
        Err(e) => Err(FastError::Io(format!("tls config error: {e}"))),
    }
}

async fn connect(req: &Request<'_>) -> Connected {
    let host = req.url.host_str().unwrap_or_default();
    let port = req.url.port_or_known_default().unwrap_or(443);
    let io_err = |what: &str, e: &dyn std::fmt::Display| {
        Connected::Failed(FastError::Io(format!("{what} {host}:{port}: {e}")))
    };
    let tcp = match TcpStream::connect((host, port)).await {
        Ok(t) => t,
        Err(e) => return io_err("error connecting to", &e),
    };
    let _ = tcp.set_nodelay(true);
    let mut builder = h2::client::Builder::new();
    builder
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .enable_push(false);
    if req.url.scheme() == "http" {
        return match builder.handshake::<_, Bytes>(tcp).await {
            Ok((send, conn)) => {
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Connected::H2(send)
            }
            Err(e) => io_err("http2 handshake with", &e),
        };
    }
    let config = match tls_config(req.insecure) {
        Ok(c) => c,
        Err(e) => return Connected::Failed(e),
    };
    let name = match rustls::pki_types::ServerName::try_from(host.to_owned()) {
        Ok(n) => n,
        Err(e) => return io_err("invalid server name for", &e),
    };
    let tls = match tokio_rustls::TlsConnector::from(config)
        .connect(name, tcp)
        .await
    {
        Ok(t) => t,
        Err(e) => return io_err("tls handshake with", &e),
    };
    if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
        return Connected::NotH2;
    }
    match builder.handshake::<_, Bytes>(tls).await {
        Ok((send, conn)) => {
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Connected::H2(send)
        }
        Err(e) => io_err("http2 handshake with", &e),
    }
}

enum RoundTripError {
    /// Failed before the response head on a reused connection's watch —
    /// safe to retry once on a fresh connection.
    Stale(FastError),
    Fatal(FastError),
}

fn head(req: &Request<'_>) -> Result<http::Request<()>, FastError> {
    let has = |name: &str| {
        req.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    let mut b = http::Request::builder()
        .method(req.method)
        .uri(req.url.as_str())
        .version(http::Version::HTTP_2);
    for (k, v) in req.headers {
        // `host` becomes `:authority`; connection-specific headers are
        // illegal in HTTP/2 (RFC 9113 §8.2.2) — reqwest drops them too.
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("keep-alive")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("upgrade")
            || k.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        b = b.header(k.to_ascii_lowercase(), v.as_str());
    }
    if let Some((ct, body)) = req.body {
        b = b
            .header("content-type", ct)
            .header("content-length", body.len());
    } else if matches!(req.method, "POST" | "PUT" | "PATCH") {
        b = b.header("content-length", 0);
    }
    if !has("accept") {
        b = b.header("accept", "*/*");
    }
    if !has("accept-encoding") && !has("range") {
        b = b.header("accept-encoding", "gzip");
    }
    b.body(())
        .map_err(|e| FastError::Io(format!("invalid request: {e}")))
}

async fn round_trip(
    send: SendRequest,
    req: &Request<'_>,
    opts: ReadOpts,
) -> Result<Exchange, RoundTripError> {
    let stale = |e: h2::Error| RoundTripError::Stale(FastError::Io(format!("http2 error: {e}")));
    let fatal = |e: FastError| RoundTripError::Fatal(e);

    let request = head(req).map_err(fatal)?;
    let mut send = send.ready().await.map_err(stale)?;
    let (response, mut stream) = send
        .send_request(request, req.body.is_none())
        .map_err(stale)?;
    if let Some((_, body)) = req.body {
        stream
            .send_data(Bytes::copy_from_slice(body), true)
            .map_err(stale)?;
    }
    let response = response.await.map_err(stale)?;

    let status = response.status().as_u16();
    let headers: Vec<(String, Vec<u8>)> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec()))
        .collect();
    let limit = opts.max_body_bytes;
    let declared = response
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let no_body = req.method == "HEAD" || status == 204 || status == 304;
    if !no_body && declared.is_some_and(|n| n > limit) {
        return Err(fatal(FastError::BodyTooLarge { limit, status }));
    }

    let keep_body = opts.body_kind != BodyKind::Discard;
    let mut body = Vec::with_capacity(if keep_body {
        declared.unwrap_or(0).min(limit) as usize
    } else {
        0
    });
    let mut recv = response.into_body();
    let mut total: u64 = 0;
    while let Some(chunk) = recv.data().await {
        let chunk = chunk.map_err(|e| fatal(FastError::Io(format!("http2 body error: {e}"))))?;
        let _ = recv.flow_control().release_capacity(chunk.len());
        total += chunk.len() as u64;
        if total > limit {
            return Err(fatal(FastError::BodyTooLarge { limit, status }));
        }
        if keep_body {
            body.extend_from_slice(&chunk);
        }
    }

    if (300..400).contains(&status) && matches!(status, 301 | 302 | 303 | 307 | 308) {
        if let Some((_, location)) = headers.iter().find(|(k, _)| k == "location") {
            if let Ok(location) = String::from_utf8(location.clone()) {
                return Ok(Exchange::Redirect { status, location });
            }
        }
    }

    super::http_fast::outcome(status, &headers, body, keep_body, limit, opts.body_kind)
        .map(Exchange::Done)
        .map_err(fatal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    #[test]
    fn eligibility() {
        assert!(eligible(&url("https://a.test/x"), false));
        assert!(eligible(&url("http://a.test/x"), true));
        // Cleartext without prior knowledge would be an h2c upgrade — reqwest's job.
        assert!(!eligible(&url("http://a.test/x"), false));
        assert!(!eligible(&url("https://u:p@a.test/x"), false));
    }

    #[test]
    fn head_matches_reqwest_header_set_and_drops_connection_headers() {
        let headers = vec![
            ("Host".to_string(), "ignored".to_string()),
            ("Connection".to_string(), "keep-alive".to_string()),
            ("X-Id".to_string(), "7".to_string()),
        ];
        let u = url("https://example.test:8443/a?b=1");
        let req = Request {
            method: "POST",
            url: &u,
            headers: &headers,
            body: Some(("application/json", b"{}")),
            timeout: Duration::from_secs(1),
            insecure: false,
        };
        let h = head(&req).unwrap();
        assert_eq!(h.uri(), "https://example.test:8443/a?b=1");
        let names: Vec<_> = h.headers().keys().map(|k| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "x-id",
                "content-type",
                "content-length",
                "accept",
                "accept-encoding"
            ]
        );
        assert_eq!(h.headers()["content-length"], "2");
        assert_eq!(h.headers()["accept-encoding"], "gzip");
    }

    /// h2c server answering `/health` with 200 "ok", `/redirect` with a 303,
    /// and `/gz` with a gzip body.
    async fn serve() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let Ok(mut conn) = h2::server::handshake(socket).await else {
                        return;
                    };
                    while let Some(Ok((request, mut respond))) = conn.accept().await {
                        let path = request.uri().path().to_owned();
                        let mut builder = http::Response::builder();
                        let body: Bytes = match path.as_str() {
                            "/redirect" => {
                                builder = builder.status(303).header("location", "/health");
                                Bytes::new()
                            }
                            "/gz" => {
                                use std::io::Write as _;
                                let mut gz = flate2::write::GzEncoder::new(
                                    Vec::new(),
                                    flate2::Compression::fast(),
                                );
                                gz.write_all(b"{\"ok\":true}").unwrap();
                                builder = builder
                                    .status(200)
                                    .header("content-type", "application/json")
                                    .header("content-encoding", "gzip");
                                Bytes::from(gz.finish().unwrap())
                            }
                            _ => {
                                builder = builder.status(200).header("content-type", "text/plain");
                                Bytes::from_static(b"ok")
                            }
                        };
                        let mut send = respond
                            .send_response(builder.body(()).unwrap(), body.is_empty())
                            .unwrap();
                        if !body.is_empty() {
                            send.send_data(body, true).unwrap();
                        }
                    }
                });
            }
        });
        addr
    }

    fn opts(kind: BodyKind) -> ReadOpts {
        ReadOpts {
            max_body_bytes: 1 << 20,
            body_kind: kind,
        }
    }

    async fn get(addr: std::net::SocketAddr, path: &str, vu: u64, kind: BodyKind) -> Exchange {
        let u = url(&format!("http://{addr}{path}"));
        let req = Request {
            method: "GET",
            url: &u,
            headers: &[],
            body: None,
            timeout: Duration::from_secs(5),
            insecure: false,
        };
        exchange(0, vu, &req, opts(kind)).await.unwrap().1.unwrap()
    }

    #[tokio::test]
    async fn prior_knowledge_round_trip_reuses_one_connection_per_vu() {
        let addr = serve().await;
        for _ in 0..3 {
            match get(addr, "/health", 101, BodyKind::Auto).await {
                Exchange::Done(o) => {
                    assert_eq!(o.status, 200);
                    assert_eq!(o.body, "ok");
                }
                Exchange::Redirect { .. } => panic!("unexpected redirect"),
            }
        }
        let _ = get(addr, "/health", 102, BodyKind::Discard).await;
        let origin = format!("h2c://{}:{}", addr.ip(), addr.port());
        let conns = shard_pool(0)
            .lock()
            .unwrap()
            .conns
            .keys()
            .filter(|(_, o)| *o == origin)
            .count();
        assert_eq!(conns, 2, "one connection per VU");
        drop_vu(101);
        drop_vu(102);
        let left = shard_pool(0)
            .lock()
            .unwrap()
            .conns
            .keys()
            .filter(|(_, o)| *o == origin)
            .count();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn redirects_surface_and_gzip_is_decoded() {
        let addr = serve().await;
        match get(addr, "/redirect", 201, BodyKind::Auto).await {
            Exchange::Redirect { status, location } => {
                assert_eq!(status, 303);
                assert_eq!(location, "/health");
            }
            Exchange::Done(_) => panic!("expected a redirect"),
        }
        match get(addr, "/gz", 201, BodyKind::Auto).await {
            Exchange::Done(o) => {
                assert_eq!(o.body, "{\"ok\":true}");
                assert!(!o.headers.contains_key("content-encoding"));
            }
            Exchange::Redirect { .. } => panic!("unexpected redirect"),
        }
        drop_vu(201);
    }

    #[tokio::test]
    async fn lean_output_keeps_status_only() {
        let addr = serve().await;
        match get(addr, "/health", 301, BodyKind::Discard).await {
            Exchange::Done(o) => {
                assert_eq!(o.status, 200);
                assert!(o.body.is_empty() && o.headers.is_empty());
            }
            Exchange::Redirect { .. } => panic!("unexpected redirect"),
        }
        drop_vu(301);
    }
}
