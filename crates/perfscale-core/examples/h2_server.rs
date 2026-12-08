use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("H2_ADDR").ok())
        .unwrap_or_else(|| "127.0.0.1:50053".to_string());
    let listener = TcpListener::bind(&addr).await?;
    println!("HTTP/2 prior-knowledge server listening on {addr}");
    loop {
        let (mut socket, _) = listener.accept().await?;
        tokio::spawn(async move {
            let mut preface = [0; 24];
            let Ok(read) = socket.peek(&mut preface).await else {
                return;
            };
            if read < 3 || &preface[..3] != b"PRI" {
                let mut request = vec![0; 16 * 1024];
                loop {
                    let Ok(read) = socket.read(&mut request).await else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                    if socket.write_all(response).await.is_err() {
                        break;
                    }
                }
                return;
            }
            let mut connection = match h2::server::handshake(socket).await {
                Ok(connection) => connection,
                Err(_) => return,
            };
            while let Some(incoming) = connection.accept().await {
                let Ok((_request, mut respond)) = incoming else {
                    break;
                };
                let response = http::Response::builder()
                    .status(200)
                    .header("content-type", "text/plain")
                    .body(())
                    .unwrap();
                let Ok(mut stream) = respond.send_response(response, false) else {
                    break;
                };
                let _ = stream.send_data(bytes::Bytes::from_static(b"ok"), true);
            }
        });
    }
}
