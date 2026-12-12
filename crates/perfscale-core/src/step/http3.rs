use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};

use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicClientConfig;

use crate::rt::time::Duration;
use crate::rt::Instant;

use super::http::{
    decode_body, header_map_to_json, BodyKind, ClientPool, ExchangeError, HttpOutcome,
};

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
        for (name, value) in request.headers {
            if strip_sensitive_headers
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
            builder = builder.header(name, value);
        }
        if let Some((content_type, _)) = body {
            builder = builder.header(http::header::CONTENT_TYPE, content_type);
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
        let reason = response.status().canonical_reason().unwrap_or("");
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
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let headers = if request.body_kind == BodyKind::Discard {
            serde_json::Map::new()
        } else {
            header_map_to_json(response.headers())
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
        let (response_body, body_base64) = if request.body_kind == BodyKind::Discard {
            (String::new(), None)
        } else {
            decode_body(response_body, request.body_kind, content_type.as_deref())
        };
        return Ok(HttpOutcome {
            status,
            reason,
            headers,
            duration_ms: 0.0,
            body: response_body,
            body_base64,
        });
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
    use quinn::crypto::rustls::QuicServerConfig;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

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
                            let mut body = Vec::new();
                            while let Ok(Some(mut chunk)) = stream.recv_data().await {
                                let bytes = chunk.copy_to_bytes(chunk.remaining());
                                body.extend_from_slice(&bytes);
                            }
                            if body.is_empty() {
                                body.extend_from_slice(b"ok");
                            }
                            let response = if request.uri().path() == "/redirect" {
                                http::Response::builder()
                                    .status(303)
                                    .header("location", "/redirected")
                                    .body(())
                                    .unwrap()
                            } else {
                                http::Response::builder()
                                    .status(200)
                                    .header("content-type", "text/plain")
                                    .header("x-method", request.method().as_str())
                                    .body(())
                                    .unwrap()
                            };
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
    async fn enforces_the_response_body_cap() {
        let address = server().await;
        let mut request = request(address, "GET", None);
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
    async fn requires_tls() {
        let request = Http3Request {
            url: "http://localhost:443/",
            ..request("127.0.0.1:443".parse().unwrap(), "GET", None)
        };
        let (_, error) = exchange(request).await.unwrap_err();
        assert!(matches!(error, ExchangeError::Protocol(message) if message.contains("https")));
    }
}
