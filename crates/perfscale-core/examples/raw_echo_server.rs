use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

async fn tcp_echo(mut stream: TcpStream) -> std::io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        stream.write_all(&buf[..n]).await?;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("ECHO_ADDR").ok())
        .unwrap_or_else(|| "127.0.0.1:50052".to_string());
    let listener = TcpListener::bind(&addr).await?;
    let udp = UdpSocket::bind(&addr).await?;
    println!("raw TCP/UDP echo server listening on {addr}");

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                tokio::spawn(async move {
                    let _ = tcp_echo(stream).await;
                });
            }
            received = async {
                let mut buf = vec![0; 65_507];
                let (n, peer) = udp.recv_from(&mut buf).await?;
                Ok::<_, std::io::Error>((buf, n, peer))
            } => {
                let (buf, n, peer) = received?;
                udp.send_to(&buf[..n], peer).await?;
            }
        }
    }
}
