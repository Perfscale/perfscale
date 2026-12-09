use std::sync::Arc;

use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("H3_ADDR").ok())
        .unwrap_or_else(|| "127.0.0.1:50054".to_string());
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
                certificate.key_pair.serialize_der(),
            )),
        )?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    let mut transport = quinn::TransportConfig::default();
    transport
        .enable_segmentation_offload(true)
        .max_concurrent_bidi_streams(1024u32.into());
    config.transport_config(Arc::new(transport));
    let endpoint = quinn::Endpoint::server(config, addr.parse()?)?;
    println!("HTTP/3 server listening on {}", endpoint.local_addr()?);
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
                    let Ok((_request, mut stream)) = resolver.resolve_request().await else {
                        return;
                    };
                    while let Ok(Some(mut chunk)) = stream.recv_data().await {
                        let _ = chunk.copy_to_bytes(chunk.remaining());
                    }
                    let response = http::Response::builder()
                        .status(200)
                        .header("content-type", "text/plain")
                        .body(())
                        .unwrap();
                    if stream.send_response(response).await.is_ok() {
                        let _ = stream.send_data(Bytes::from_static(b"ok")).await;
                        let _ = stream.finish().await;
                    }
                });
            }
        });
    }
    Ok(())
}
