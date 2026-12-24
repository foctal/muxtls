use std::net::SocketAddr;

use bytes::Bytes;
use muxtls::{ClientConfig, Endpoint};

#[tokio::main]
async fn main() -> muxtls::Result<()> {
    let path = std::env::args_os().nth(1).ok_or_else(|| {
        muxtls::Error::Config("pass the DER certificate path printed by echo_server".into())
    })?;
    let cert = rustls::pki_types::CertificateDer::from(std::fs::read(path)?);
    let endpoint = Endpoint::client(ClientConfig::with_custom_roots(vec![cert])?);
    let addr: SocketAddr = "127.0.0.1:4433".parse().expect("valid address");

    let connection = endpoint.connect(addr, "localhost")?.await?;
    let (send, recv) = connection.open_bi().await?;

    send.write_chunk(Bytes::from_static(b"hello from client"))
        .await?;
    send.finish().await?;

    while let Some(chunk) = recv.read_chunk().await? {
        println!("echo: {}", String::from_utf8_lossy(&chunk));
    }

    connection.close("client done").await?;
    connection.wait_closed().await;
    Ok(())
}
