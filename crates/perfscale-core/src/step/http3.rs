use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicClientConfig;

use crate::rt::time::Duration;
use crate::rt::Instant;

use super::http::{BodyKind, ClientPool, ExchangeError, HttpOutcome};
use super::http_fast::FastError;

type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

pub(crate) struct Http3Request<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(String, String)],
    pub body: Option<(&'a str, &'a [u8])>,
    pub timeout: Duration,
    pub insecure: bool,
    pub pool: ClientPool,
    pub source_ip: Option<IpAddr>,
    pub shard: usize,
    pub vu_id: u64,
    pub body_kind: BodyKind,
    pub max_body_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ConnectionKey {
    authority: String,
    insecure: bool,
    pool: ClientPool,
    shard: usize,
    vu_id: u64,
    source_ip: Option<IpAddr>,
}

struct Http3Connection {
    sender: Sender,
    _endpoint: quinn::Endpoint,
}

type ConnectionMap = std::sync::RwLock<HashMap<ConnectionKey, Arc<Http3Connection>>>;

/// Live connections of client shard `shard`. One map per shard (one thread
/// under the thread-per-core executor) keeps the per-request lookup off a
/// lock every core contends on.
fn connections(shard: usize) -> &'static ConnectionMap {
    static CONNECTIONS: OnceLock<Vec<ConnectionMap>> = OnceLock::new();
    let maps = CONNECTIONS.get_or_init(|| {
        (0..super::actions::client_shard_count() + 1)
            .map(|_| ConnectionMap::default())
            .collect()
    });
    &maps[shard % maps.len()]
}

/// Close every HTTP/3 connection of an exited VU (`per-vu` and `dedicated`
/// pools both keep one per VU).
pub(crate) fn drop_vu(vu_id: u64) {
    for shard in 0..super::actions::client_shard_count() + 1 {
        connections(shard)
            .write()
            .unwrap()
            .retain(|key, _| key.vu_id != vu_id);
    }
}

pub(crate) async fn exchange(
    request: Http3Request<'_>,
) -> Result<HttpOutcome, (f64, ExchangeError)> {
    let started = Instant::now();
    let timeout = request.timeout;
    match tokio::time::timeout(timeout, exchange_inner(request)).await {
        Ok(Ok(mut outcome)) => {
            outcome.duration_ms = started.elapsed().as_secs_f64() * 1000.0;
            Ok(outcome)
        }
        Ok(Err(error)) => Err((
            started.elapsed().as_secs_f64() * 1000.0,
            match error {
                Http3Error::Protocol(message) => ExchangeError::Protocol(message),
                Http3Error::BodyTooLarge { limit, status } => {
                    ExchangeError::BodyTooLarge { limit, status }
                }
            },
        )),
        Err(_) => Err((
            started.elapsed().as_secs_f64() * 1000.0,
            ExchangeError::Protocol(format!("TIMEOUT after {}ms", timeout.as_millis())),
        )),
    }
}

enum Http3Error {
    Protocol(String),
    BodyTooLarge { limit: u64, status: u16 },
}

impl From<String> for Http3Error {
    fn from(message: String) -> Self {
        Self::Protocol(message)
    }
}

impl From<FastError> for Http3Error {
    fn from(error: FastError) -> Self {
        match error {
            FastError::Io(message) => Self::Protocol(message),
            FastError::BodyTooLarge { limit, status } => Self::BodyTooLarge { limit, status },
            FastError::Timeout => unreachable!("HTTP/3 handles timeouts outside exchange_inner"),
        }
    }
}

fn request_headers(
    headers: &[(String, String)],
    content_type: Option<&str>,
    strip_sensitive: bool,
) -> Result<Vec<(http::HeaderName, http::HeaderValue)>, http::Error> {
    use http::header::{HeaderName, HeaderValue};

    let has = |name: &str| {
        headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    let mut result = Vec::with_capacity(headers.len() + 3);
    for (name, value) in headers {
        if strip_sensitive
            && [
                "authorization",
                "cookie",
                "proxy-authorization",
                "www-authenticate",
            ]
            .iter()
            .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
        {
            continue;
        }
        result.push((
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        ));
    }
    if let Some(content_type) = content_type {
        result.push((
            http::header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)?,
        ));
    }
    if !has("accept") {
        result.push((http::header::ACCEPT, HeaderValue::from_static("*/*")));
    }
    if !has("accept-encoding") && !has("range") {
        result.push((
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip"),
        ));
    }
    Ok(result)
}

async fn exchange_inner(request: Http3Request<'_>) -> Result<HttpOutcome, Http3Error> {
    let mut url = reqwest::Url::parse(request.url)
        .map_err(|error| Http3Error::Protocol(error.to_string()))?;
    let mut method = Cow::Borrowed(request.method);
    let mut body = request.body;
    let mut strip_sensitive_headers = false;
    for redirect_count in 0..=10 {
        if url.scheme() != "https" {
            return Err(Http3Error::Protocol(
                "HTTP/3 requires an https:// URL".to_string(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| "HTTP/3 URL has no host".to_string())?
            .trim_matches(['[', ']'])
            .to_string();
        let authority = format!("{host}:{}", url.port().unwrap_or(443));
        let key = ConnectionKey {
            authority,
            insecure: request.insecure,
            pool: request.pool,
            shard: if request.pool == ClientPool::PerVu {
                request.shard
            } else {
                0
            },
            // `dedicated` gives each VU its own QUIC connection. `per-vu`
            // keeps one per shard: QUIC multiplexes without head-of-line
            // blocking, and a connection (with its own UDP endpoint) per VU
            // measured slower in the http3 bench suite.
            vu_id: if request.pool == ClientPool::Dedicated {
                request.vu_id
            } else {
                0
            },
            source_ip: request.source_ip,
        };
        let map_shard = if request.pool == ClientPool::Shared {
            super::actions::client_shard_count()
        } else {
            request.shard
        };
        let connection = connection(map_shard, key, &host, &url).await?;
        let outgoing_method = http::Method::from_bytes(method.as_bytes())
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        let mut builder = http::Request::builder()
            .method(outgoing_method)
            .uri(url.as_str());
        for (name, value) in request_headers(
            request.headers,
            body.map(|(content_type, _)| content_type),
            strip_sensitive_headers,
        )
        .map_err(|error| Http3Error::Protocol(error.to_string()))?
        {
            builder = builder.header(name, value);
        }
        let outgoing = builder
            .body(())
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        let mut sender = connection.sender.clone();
        let mut stream = sender
            .send_request(outgoing)
            .await
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        if let Some((_, bytes)) = body {
            stream
                .send_data(Bytes::copy_from_slice(bytes))
                .await
                .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        }
        stream
            .finish()
            .await
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        let response = stream
            .recv_response()
            .await
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| Http3Error::Protocol(format!("HTTP {status} has no location")))?;
            let next = url
                .join(location)
                .map_err(|error| Http3Error::Protocol(error.to_string()))?;
            if redirect_count == 10 {
                return Err(Http3Error::Protocol("too many redirects".to_string()));
            }
            let to_get = status == 303 && method != "HEAD"
                || matches!(status, 301 | 302) && method == "POST";
            if to_get {
                method = Cow::Borrowed("GET");
                body = None;
            }
            strip_sensitive_headers |= (url.host_str(), url.port_or_known_default())
                != (next.host_str(), next.port_or_known_default());
            url = next;
            continue;
        }
        let content_length = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if content_length.is_some_and(|length| length > request.max_body_bytes) {
            return Err(Http3Error::BodyTooLarge {
                limit: request.max_body_bytes,
                status,
            });
        }
        let headers = if request.body_kind == BodyKind::Discard {
            Vec::new()
        } else {
            response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect::<Vec<_>>()
        };
        let mut response_body = Vec::with_capacity(
            content_length
                .unwrap_or(0)
                .min(request.max_body_bytes)
                .min(64 * 1024) as usize,
        );
        let mut received = 0usize;
        while let Some(mut chunk) = stream
            .recv_data()
            .await
            .map_err(|error| Http3Error::Protocol(error.to_string()))?
        {
            received = received.saturating_add(chunk.remaining());
            if received > request.max_body_bytes as usize {
                return Err(Http3Error::BodyTooLarge {
                    limit: request.max_body_bytes,
                    status,
                });
            }
            if request.body_kind != BodyKind::Discard {
                response_body.reserve(chunk.remaining());
                while chunk.has_remaining() {
                    let bytes = chunk.chunk();
                    response_body.extend_from_slice(bytes);
                    chunk.advance(bytes.len());
                }
            }
        }
        return super::http_fast::outcome(
            status,
            &headers,
            response_body,
            request.body_kind != BodyKind::Discard,
            request.max_body_bytes,
            request.body_kind,
        )
        .map_err(Http3Error::from);
    }
    unreachable!()
}

async fn connection(
    map_shard: usize,
    key: ConnectionKey,
    host: &str,
    url: &reqwest::Url,
) -> Result<Arc<Http3Connection>, Http3Error> {
    let cached = connections(map_shard)
        .read()
        .unwrap()
        .get(&key)
        .map(Arc::clone);
    if let Some(connection) = cached {
        return Ok(connection);
    }
    let port = url.port().unwrap_or(443);
    let mut addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| Http3Error::Protocol(error.to_string()))?
        .filter(|address| {
            key.source_ip
                .is_none_or(|source| source.is_ipv4() == address.is_ipv4())
        })
        .collect();
    addresses.sort_by_key(SocketAddr::is_ipv6);
    if addresses.is_empty() {
        return Err(Http3Error::Protocol(format!(
            "DNS returned no usable addresses for {host}"
        )));
    }
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    if key.insecure {
        tls.dangerous()
            .set_certificate_verifier(super::grpc::no_verify_verifier());
    }
    let crypto =
        QuicClientConfig::try_from(tls).map_err(|error| Http3Error::Protocol(error.to_string()))?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .enable_segmentation_offload(true)
        .max_concurrent_bidi_streams(1024u32.into());
    client_config.transport_config(Arc::new(transport));
    let mut connected = None;
    let mut last_error = String::new();
    for remote in addresses {
        let bind_ip = key.source_ip.unwrap_or(if remote.is_ipv4() {
            IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::from(std::net::Ipv6Addr::UNSPECIFIED)
        });
        let mut endpoint = quinn::Endpoint::client(SocketAddr::new(bind_ip, 0))
            .map_err(|error| Http3Error::Protocol(error.to_string()))?;
        endpoint.set_default_client_config(client_config.clone());
        match endpoint.connect(remote, host) {
            Ok(connecting) => match connecting.await {
                Ok(quic) => {
                    connected = Some((quic, endpoint));
                    break;
                }
                Err(error) => last_error = error.to_string(),
            },
            Err(error) => last_error = error.to_string(),
        }
    }
    let (quic, endpoint) = connected
        .ok_or_else(|| Http3Error::Protocol(format!("HTTP/3 connection failed: {last_error}")))?;
    let (mut driver, sender) = h3::client::new(h3_quinn::Connection::new(quic))
        .await
        .map_err(|error| Http3Error::Protocol(error.to_string()))?;
    tokio::spawn(async move {
        let _ = std::future::poll_fn(|context| driver.poll_close(context)).await;
    });
    let connection = Arc::new(Http3Connection {
        sender,
        _endpoint: endpoint,
    });
    let mut pool = connections(map_shard).write().unwrap();
    Ok(pool
        .entry(key)
        .or_insert_with(|| Arc::clone(&connection))
        .clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use flate2::write::GzEncoder;
    use quinn::crypto::rustls::QuicServerConfig;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::io::Write as _;

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    async fn server() -> SocketAddr {
        let certificate =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = certificate.cert.der().clone();
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
            certificate.key_pair.serialize_der(),
        ));
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        let mut transport = quinn::TransportConfig::default();
        transport
            .enable_segmentation_offload(true)
            .max_concurrent_bidi_streams(1024u32.into());
        config.transport_config(Arc::new(transport));
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    let Ok(quic) = incoming.await else {
                        return;
                    };
                    let Ok(mut connection) =
                        h3::server::Connection::new(h3_quinn::Connection::new(quic)).await
                    else {
                        return;
                    };
                    while let Ok(Some(resolver)) = connection.accept().await {
                        tokio::spawn(async move {
                            let Ok((request, mut stream)) = resolver.resolve_request().await else {
                                return;
                            };
                            let mut request_body = Vec::new();
                            while let Ok(Some(mut chunk)) = stream.recv_data().await {
                                let bytes = chunk.copy_to_bytes(chunk.remaining());
                                request_body.extend_from_slice(&bytes);
                            }
                            if request_body.is_empty() {
                                request_body.extend_from_slice(b"ok");
                            }
                            if matches!(request.uri().path(), "/slow" | "/slow-bad") {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            let mut response = http::Response::builder().status(200);
                            let body = match request.uri().path() {
                                "/redirect/301" | "/redirect/302" | "/redirect/307" => {
                                    response = response
                                        .status(request.uri().path()[10..].parse::<u16>().unwrap());
                                    response = response.header("location", "/redirected");
                                    request_body
                                }
                                "/redirect-cross-chain" => {
                                    let target = request
                                        .uri()
                                        .query()
                                        .and_then(|query| query.strip_prefix("target="))
                                        .unwrap();
                                    response = response.status(307).header(
                                        "location",
                                        format!("https://localhost:{target}/redirect-final"),
                                    );
                                    request_body
                                }
                                "/redirect-final" => {
                                    response =
                                        response.status(307).header("location", "/echo-headers");
                                    request_body
                                }
                                "/redirect" => {
                                    response =
                                        response.status(303).header("location", "/redirected");
                                    request_body
                                }
                                "/redirect-chain" => {
                                    response =
                                        response.status(307).header("location", "/redirect-cross");
                                    request_body
                                }
                                "/redirect-cross" => {
                                    response = response.status(303).header(
                                        "location",
                                        format!(
                                            "https://127.0.0.1:{}/echo-headers",
                                            address.port()
                                        ),
                                    );
                                    request_body
                                }
                                "/gz" => {
                                    let body = gzip(br#"{"ok":true}"#);
                                    response = response
                                        .header("content-type", "application/json")
                                        .header("content-encoding", "gzip")
                                        .header("content-length", body.len());
                                    body
                                }
                                "/gz-bad" | "/slow-bad" => {
                                    response = response.header("content-encoding", "gzip");
                                    b"not a gzip stream".to_vec()
                                }
                                "/gz-bomb" => {
                                    let body = gzip(&vec![0; 1024 * 1024]);
                                    response = response
                                        .header("content-encoding", "gzip")
                                        .header("content-length", body.len());
                                    body
                                }
                                path if path.starts_with("/sized/") => {
                                    let len = path[7..].parse::<usize>().unwrap();
                                    response = response
                                        .header("content-type", "text/plain")
                                        .header("content-length", len);
                                    vec![b'x'; len]
                                }
                                "/echo-headers" => {
                                    let headers = request
                                        .headers()
                                        .iter()
                                        .map(|(name, value)| {
                                            (
                                                name.as_str().to_owned(),
                                                serde_json::Value::String(
                                                    value.to_str().unwrap().to_owned(),
                                                ),
                                            )
                                        })
                                        .collect::<serde_json::Map<_, _>>();
                                    response = response.header("content-type", "application/json");
                                    serde_json::to_vec(&headers).unwrap()
                                }
                                _ => {
                                    response = response
                                        .header("content-type", "text/plain")
                                        .header("content-length", request_body.len())
                                        .header("x-method", request.method().as_str());
                                    request_body
                                }
                            };
                            let response = response.body(()).unwrap();
                            if stream.send_response(response).await.is_ok() {
                                let _ = stream.send_data(Bytes::from(body)).await;
                                let _ = stream.finish().await;
                            }
                        });
                    }
                });
            }
        });
        address
    }

    fn request<'a>(
        address: SocketAddr,
        method: &'a str,
        body: Option<(&'a str, &'a [u8])>,
    ) -> Http3Request<'a> {
        Http3Request {
            url: Box::leak(format!("https://localhost:{}/", address.port()).into_boxed_str()),
            method,
            headers: &[],
            body,
            timeout: Duration::from_secs(5),
            insecure: true,
            pool: ClientPool::Shared,
            source_ip: None,
            shard: 0,
            vu_id: 0,
            body_kind: BodyKind::Auto,
            max_body_bytes: 1024,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn exchanges_reuse_quic_connection_and_send_request_bodies() {
        let address = server().await;
        let first = exchange(request(address, "GET", None)).await.unwrap();
        assert_eq!(first.status, 200);
        assert_eq!(first.body, "ok");
        assert_eq!(first.headers["x-method"], "GET");

        let second = exchange(request(
            address,
            "POST",
            Some(("text/plain", b"hello over QUIC")),
        ))
        .await
        .unwrap();
        assert_eq!(second.body, "hello over QUIC");
        assert_eq!(second.headers["x-method"], "POST");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn http_step_selects_the_http3_transport() {
        let address = server().await;
        let output = super::super::http::http_action(
            &serde_json::json!({
                "url": format!("https://localhost:{}/", address.port()),
                "version": "http3",
                "insecure": true
            }),
            "h3 step",
            &super::super::context::Context::new(),
        )
        .await;
        assert!(output.success, "{:?}", output.logs);
        assert_eq!(output.value["status"], 200);
        assert_eq!(output.http_sample.unwrap().status, 200);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn follows_redirects_and_rewrites_post_to_get() {
        let address = server().await;
        let url =
            Box::leak(format!("https://localhost:{}/redirect", address.port()).into_boxed_str());
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "POST", Some(("text/plain", b"redirect me")))
        })
        .await
        .unwrap();
        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.body, "ok");
        assert_eq!(outcome.headers["x-method"], "GET");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn redirects_rewrite_only_the_specified_methods() {
        let address = server().await;
        for status in [301, 302] {
            let url = Box::leak(
                format!("https://localhost:{}/redirect/{status}", address.port()).into_boxed_str(),
            );
            let outcome = exchange(Http3Request {
                url,
                ..request(address, "POST", Some(("text/plain", b"redirect me")))
            })
            .await
            .unwrap();
            assert_eq!(outcome.headers["x-method"], "GET");
            assert_eq!(outcome.body, "ok");
        }

        let url = Box::leak(
            format!("https://localhost:{}/redirect/307", address.port()).into_boxed_str(),
        );
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "POST", Some(("text/plain", b"redirect me")))
        })
        .await
        .unwrap();
        assert_eq!(outcome.headers["x-method"], "POST");
        assert_eq!(outcome.body, "redirect me");

        let url =
            Box::leak(format!("https://localhost:{}/redirect", address.port()).into_boxed_str());
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "HEAD", None)
        })
        .await
        .unwrap();
        assert_eq!(outcome.headers["x-method"], "HEAD");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn redirect_chains_keep_stripping_sensitive_headers() {
        let first = server().await;
        let second = server().await;
        let url = Box::leak(
            format!(
                "https://localhost:{}/redirect-cross-chain?target={}",
                first.port(),
                second.port()
            )
            .into_boxed_str(),
        );
        let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];
        let outcome = exchange(Http3Request {
            url,
            headers: &headers,
            ..request(first, "GET", None)
        })
        .await
        .unwrap();
        let headers: serde_json::Value = serde_json::from_str(&outcome.body).unwrap();
        assert!(headers.get("authorization").is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cross_host_redirects_strip_sensitive_headers() {
        let address = server().await;
        let url = Box::leak(
            format!("https://localhost:{}/redirect-cross", address.port()).into_boxed_str(),
        );
        let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];
        let outcome = exchange(Http3Request {
            url,
            headers: &headers,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        let headers: serde_json::Value = serde_json::from_str(&outcome.body).unwrap();
        assert!(headers.get("authorization").is_none());
        assert_eq!(headers["accept"], "*/*");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn http_step_sends_multipart_bodies() {
        let address = server().await;
        let output = super::super::http::http_action(
            &serde_json::json!({
                "url": format!("https://localhost:{}/", address.port()),
                "version": "http3",
                "insecure": true,
                "multipart": [{ "name": "description", "value": "hello over QUIC" }]
            }),
            "h3 multipart",
            &super::super::context::Context::new(),
        )
        .await;
        assert!(output.success, "{:?}", output.logs);
        let body = output.value["body"].as_str().unwrap();
        assert!(body.contains("name=\"description\""));
        assert!(body.contains("hello over QUIC"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn enforces_the_response_body_cap() {
        let address = server().await;
        let mut request = self::request(address, "GET", None);
        request.max_body_bytes = 1;
        let (_, error) = exchange(request).await.unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::BodyTooLarge {
                limit: 1,
                status: 200
            }
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn decodes_gzip_responses_and_removes_compressed_headers() {
        let address = server().await;
        let url = Box::leak(format!("https://localhost:{}/gz", address.port()).into_boxed_str());
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.body, r#"{"ok":true}"#);
        assert!(!outcome.headers.contains_key("content-encoding"));
        assert!(!outcome.headers.contains_key("content-length"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn requests_gzip_and_any_content_by_default() {
        let address = server().await;
        let url = Box::leak(
            format!("https://localhost:{}/echo-headers", address.port()).into_boxed_str(),
        );
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        let headers: serde_json::Value = serde_json::from_str(&outcome.body).unwrap();
        assert_eq!(headers["accept"], "*/*");
        assert_eq!(headers["accept-encoding"], "gzip");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn preserves_a_user_accept_encoding_header() {
        let address = server().await;
        let url = Box::leak(
            format!("https://localhost:{}/echo-headers", address.port()).into_boxed_str(),
        );
        let headers = vec![("Accept-Encoding".to_string(), "identity".to_string())];
        let outcome = exchange(Http3Request {
            url,
            headers: &headers,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        let headers: serde_json::Value = serde_json::from_str(&outcome.body).unwrap();
        assert_eq!(headers["accept-encoding"], "identity");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn range_requests_do_not_add_accept_encoding() {
        let address = server().await;
        let url = Box::leak(
            format!("https://localhost:{}/echo-headers", address.port()).into_boxed_str(),
        );
        let headers = vec![("Range".to_string(), "bytes=0-1".to_string())];
        let outcome = exchange(Http3Request {
            url,
            headers: &headers,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        let headers: serde_json::Value = serde_json::from_str(&outcome.body).unwrap();
        assert!(headers.get("accept-encoding").is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reports_malformed_gzip_without_panicking() {
        let address = server().await;
        let url =
            Box::leak(format!("https://localhost:{}/gz-bad", address.port()).into_boxed_str());
        let (_, error) = exchange(Http3Request {
            url,
            ..request(address, "GET", None)
        })
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::Protocol(message) if message.contains("error decoding response body")
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn enforces_the_body_cap_after_gzip_decompression() {
        let address = server().await;
        let url =
            Box::leak(format!("https://localhost:{}/gz-bomb", address.port()).into_boxed_str());
        let mut request = self::request(address, "GET", None);
        request.url = url;
        request.max_body_bytes = 64 * 1024;
        let (_, error) = exchange(request).await.unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::BodyTooLarge {
                limit: 65536,
                status: 200
            }
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn discard_skips_gzip_decoding_and_response_headers() {
        let address = server().await;
        let url = Box::leak(format!("https://localhost:{}/gz", address.port()).into_boxed_str());
        let mut request = self::request(address, "GET", None);
        request.url = url;
        request.body_kind = BodyKind::Discard;
        let outcome = exchange(request).await.unwrap();
        assert_eq!(outcome.status, 200);
        assert!(outcome.body.is_empty());
        assert!(outcome.body_base64.is_none());
        assert!(outcome.headers.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn connection_maps_cover_the_shared_shard_and_wrap_indices() {
        let shared = super::super::actions::client_shard_count();
        assert!(!std::ptr::eq(connections(0), connections(shared)));
        assert!(!std::ptr::eq(connections(0), connections(1)));
        assert!(std::ptr::eq(connections(1), connections(1 + shared + 1)));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn drop_vu_removes_dedicated_connections() {
        let address = server().await;
        let vu_id = next_random(&mut 0x1234);
        let mut request = self::request(address, "GET", None);
        request.pool = ClientPool::Dedicated;
        request.vu_id = vu_id;
        exchange(request).await.unwrap();
        let key = connections(0)
            .read()
            .unwrap()
            .keys()
            .find(|key| key.vu_id == vu_id)
            .cloned()
            .unwrap();
        let (key, connection) = connections(0).write().unwrap().remove_entry(&key).unwrap();
        let shared = super::super::actions::client_shard_count();
        connections(shared).write().unwrap().insert(key, connection);
        drop_vu(vu_id);
        for shard in 0..super::super::actions::client_shard_count() + 1 {
            assert!(connections(shard)
                .read()
                .unwrap()
                .keys()
                .all(|key| key.vu_id != vu_id));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn pools_use_their_own_shard_and_vu_keys() {
        let address = server().await;
        let shared = super::super::actions::client_shard_count();
        let vu_id = 0xfeed_u64;

        let mut request = self::request(address, "GET", None);
        request.pool = ClientPool::Shared;
        request.shard = 1;
        request.vu_id = vu_id;
        exchange(request).await.unwrap();
        assert!(connections(shared)
            .read()
            .unwrap()
            .keys()
            .any(|key| { key.pool == ClientPool::Shared && key.shard == 0 && key.vu_id == 0 }));

        let mut request = self::request(address, "GET", None);
        request.pool = ClientPool::PerVu;
        request.shard = 1;
        request.vu_id = vu_id;
        exchange(request).await.unwrap();
        assert!(connections(1)
            .read()
            .unwrap()
            .keys()
            .any(|key| { key.pool == ClientPool::PerVu && key.shard == 1 && key.vu_id == 0 }));

        let mut request = self::request(address, "GET", None);
        request.pool = ClientPool::Dedicated;
        request.shard = 1;
        request.vu_id = vu_id;
        exchange(request).await.unwrap();
        assert!(connections(1).read().unwrap().keys().any(|key| {
            key.pool == ClientPool::Dedicated && key.shard == 0 && key.vu_id == vu_id
        }));
        drop_vu(vu_id);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reports_positive_subsecond_durations() {
        let address = server().await;
        let url = Box::leak(format!("https://localhost:{}/slow", address.port()).into_boxed_str());
        let outcome = exchange(Http3Request {
            url,
            ..request(address, "GET", None)
        })
        .await
        .unwrap();
        assert!(outcome.duration_ms >= 50.0, "{}", outcome.duration_ms);
        assert!(outcome.duration_ms < 500.0, "{}", outcome.duration_ms);

        let url =
            Box::leak(format!("https://localhost:{}/slow-bad", address.port()).into_boxed_str());
        let (duration, error) = exchange(Http3Request {
            url,
            ..request(address, "GET", None)
        })
        .await
        .unwrap_err();
        assert!(matches!(error, ExchangeError::Protocol(_)));
        assert!(duration >= 50.0, "{duration}");
        assert!(duration < 500.0, "{duration}");

        let url = Box::leak(format!("https://localhost:{}/slow", address.port()).into_boxed_str());
        let mut request = self::request(address, "GET", None);
        request.url = url;
        request.timeout = Duration::from_millis(10);
        let (duration, error) = exchange(request).await.unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::Protocol(message) if message == "TIMEOUT after 10ms"
        ));
        assert!(duration >= 10.0, "{duration}");
        assert!(duration < 500.0, "{duration}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn accepts_a_response_exactly_at_the_body_cap() {
        let address = server().await;
        let url =
            Box::leak(format!("https://localhost:{}/sized/64", address.port()).into_boxed_str());
        let mut request = self::request(address, "GET", None);
        request.url = url;
        request.max_body_bytes = 64;
        let outcome = exchange(request).await.unwrap();
        assert_eq!(outcome.body.len(), 64);

        let url =
            Box::leak(format!("https://localhost:{}/sized/65", address.port()).into_boxed_str());
        let mut request = self::request(address, "GET", None);
        request.url = url;
        request.max_body_bytes = 64;
        let (_, error) = exchange(request).await.unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::BodyTooLarge {
                limit: 64,
                status: 200
            }
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn binds_an_ipv4_source_address() {
        let address = server().await;
        let mut request = self::request(address, "GET", None);
        request.source_ip = Some(IpAddr::from(std::net::Ipv4Addr::LOCALHOST));
        let outcome = exchange(request).await.unwrap();
        assert_eq!(outcome.status, 200);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn requires_tls() {
        let request = Http3Request {
            url: "http://localhost:443/",
            ..request("127.0.0.1:443".parse().unwrap(), "GET", None)
        };
        let (_, error) = exchange(request).await.unwrap_err();
        assert!(matches!(
            error,
            ExchangeError::Protocol(message) if message == "HTTP/3 requires an https:// URL"
        ));
    }

    fn next_random(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    fn random_case(state: &mut u64, value: &str) -> String {
        value
            .bytes()
            .map(|byte| {
                if next_random(state).is_multiple_of(2) {
                    byte.to_ascii_uppercase() as char
                } else {
                    byte.to_ascii_lowercase() as char
                }
            })
            .collect()
    }

    #[test]
    fn generated_request_headers_preserve_user_values_and_default_rules() {
        const NAMES: &[&str] = &[
            "accept",
            "accept-encoding",
            "range",
            "x-generated",
            "authorization",
            "cookie",
            "proxy-authorization",
            "www-authenticate",
        ];
        let mut state = 0x5eed_u64;
        for _ in 0..2_000 {
            let count = (next_random(&mut state) % 12) as usize;
            let input = (0..count)
                .map(|index| {
                    let name_index = (next_random(&mut state) as usize) % NAMES.len();
                    let name = random_case(&mut state, NAMES[name_index]);
                    (name, format!("value-{index}"))
                })
                .collect::<Vec<_>>();
            for strip_sensitive in [false, true] {
                let output = request_headers(&input, None, strip_sensitive).unwrap();
                let expected = input
                    .iter()
                    .filter(|(name, _)| {
                        !strip_sensitive
                            || ![
                                "authorization",
                                "cookie",
                                "proxy-authorization",
                                "www-authenticate",
                            ]
                            .iter()
                            .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
                    })
                    .collect::<Vec<_>>();
                let expected_len = expected.len();
                for ((name, value), (expected_name, expected_value)) in output.iter().zip(expected)
                {
                    assert_eq!(name.as_str(), expected_name.to_ascii_lowercase());
                    assert_eq!(value.to_str().unwrap(), expected_value);
                }
                let has = |name: &str| input.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
                let add_accept = !has("accept");
                let add_encoding = !has("accept-encoding") && !has("range");
                assert_eq!(
                    output.len(),
                    expected_len + usize::from(add_accept) + usize::from(add_encoding)
                );
                let mut automatic = &output[expected_len..];
                if add_accept {
                    assert_eq!(automatic[0].0, http::header::ACCEPT);
                    assert_eq!(automatic[0].1, "*/*");
                    automatic = &automatic[1..];
                }
                if add_encoding {
                    assert_eq!(automatic[0].0, http::header::ACCEPT_ENCODING);
                    assert_eq!(automatic[0].1, "gzip");
                    automatic = &automatic[1..];
                }
                assert!(automatic.is_empty());
            }
        }
    }

    #[test]
    fn generated_gzip_bodies_roundtrip_through_the_shared_outcome() {
        let mut state = 0xabc123_u64;
        for index in 0_u64..1_000 {
            let len = (next_random(&mut state) % (64 * 1024 + 1)) as usize;
            let body = if index.is_multiple_of(2) {
                (0..len)
                    .map(|_| char::from((next_random(&mut state) % 95 + 32) as u8))
                    .collect::<String>()
                    .into_bytes()
            } else {
                (0..len)
                    .map(|_| next_random(&mut state) as u8)
                    .collect::<Vec<_>>()
            };
            let compressed = gzip(&body);
            let headers = vec![
                ("content-encoding".to_string(), b"gzip".to_vec()),
                (
                    "content-length".to_string(),
                    compressed.len().to_string().into_bytes(),
                ),
            ];
            let outcome = super::super::http_fast::outcome(
                200,
                &headers,
                compressed,
                true,
                128 * 1024,
                BodyKind::Auto,
            )
            .unwrap();
            match String::from_utf8(body.clone()) {
                Ok(text) => {
                    assert_eq!(outcome.body, text);
                    assert!(outcome.body_base64.is_none());
                }
                Err(_) => {
                    assert!(outcome.body.is_empty());
                    assert_eq!(
                        outcome.body_base64.unwrap(),
                        base64::engine::general_purpose::STANDARD.encode(body)
                    );
                }
            }
            assert!(!outcome.headers.contains_key("content-encoding"));
            assert!(!outcome.headers.contains_key("content-length"));
        }
    }

    #[test]
    fn generated_gzip_bodies_respect_the_decompressed_limit() {
        let mut state = 0xdeadbeef_u64;
        for _ in 0..1_000 {
            let len = (next_random(&mut state) % 2_049) as usize;
            let limit = next_random(&mut state) % 2_049;
            let body = vec![b'x'; len];
            let result = super::super::http_fast::outcome(
                201,
                &[("content-encoding".to_string(), b"gzip".to_vec())],
                gzip(&body),
                true,
                limit,
                BodyKind::Auto,
            );
            if len as u64 <= limit {
                assert_eq!(result.unwrap().body.len(), len);
            } else {
                assert!(matches!(
                    result,
                    Err(FastError::BodyTooLarge {
                        limit: actual_limit,
                        status: 201
                    }) if actual_limit == limit
                ));
            }
        }
    }

    #[test]
    fn malformed_gzip_fuzz_never_panics_or_exceeds_the_limit() {
        let mut state = 0xf022_u64;
        for iteration in 0..5_000 {
            let len = (next_random(&mut state) % 257) as usize;
            let original = (0..len)
                .map(|_| next_random(&mut state) as u8)
                .collect::<Vec<_>>();
            let mut encoded = match iteration % 5 {
                0 => original,
                1 => {
                    let mut value = gzip(&original);
                    value.truncate((next_random(&mut state) as usize) % (value.len() + 1));
                    value
                }
                2 => {
                    let mut value = gzip(&original);
                    let index = (next_random(&mut state) as usize) % value.len();
                    value[index] ^= 1 << (next_random(&mut state) % 8);
                    value
                }
                3 => Vec::new(),
                _ => gzip(&[]),
            };
            let limit = next_random(&mut state) % 513;
            let headers = [
                ("content-encoding".to_string(), b"gzip".to_vec()),
                (
                    "content-type".to_string(),
                    b"application/octet-stream".to_vec(),
                ),
            ];
            let result = super::super::http_fast::outcome(
                200,
                &headers,
                std::mem::take(&mut encoded),
                true,
                limit,
                BodyKind::Auto,
            );
            match result {
                Ok(outcome) => {
                    let decoded_len = base64::engine::general_purpose::STANDARD
                        .decode(outcome.body_base64.unwrap())
                        .unwrap()
                        .len();
                    assert!(decoded_len as u64 <= limit);
                }
                Err(FastError::Io(_) | FastError::BodyTooLarge { .. }) => {}
                Err(FastError::Timeout) => panic!("unexpected timeout"),
            }
        }
    }

    #[test]
    fn malformed_header_fuzz_never_panics() {
        let mut state = 0x7ea4e25_u64;
        for _ in 0..5_000 {
            let input = (0..next_random(&mut state) % 8)
                .map(|_| {
                    let mut random_string = || {
                        (0..next_random(&mut state) % 24)
                            .map(|_| char::from(next_random(&mut state) as u8))
                            .collect::<String>()
                    };
                    (random_string(), random_string())
                })
                .collect::<Vec<_>>();
            let _ = request_headers(&input, None, next_random(&mut state).is_multiple_of(2));
        }
    }
}
