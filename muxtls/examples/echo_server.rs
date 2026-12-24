use muxtls::{Endpoint, ServerConfig};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tracing::error;

#[tokio::main]
async fn main() -> muxtls::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("muxtls=info".parse().expect("valid log filter")),
        )
        .init();

    let (server_config, cert) = ServerConfig::self_signed_for_localhost()?;
    let endpoint = Arc::new(
        Endpoint::server("127.0.0.1:4433", server_config)
            .await?
            .with_idle_timeout(Duration::from_secs(60)),
    );
    let path = format!("muxtls-echo-{}.der", std::process::id());
    std::fs::File::create_new(&path)?.write_all(cert.as_ref())?;
    println!("echo server listening on {}", endpoint.local_addr()?);
    println!("cargo run -p muxtls --example echo_client -- {path}");

    let capacity = Arc::new(tokio::sync::Semaphore::new(32));
    loop {
        let permit = capacity
            .clone()
            .acquire_owned()
            .await
            .expect("server capacity");
        let (socket, _) = endpoint.accept_tcp().await?;
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let connection = match endpoint.accept_from(socket).await {
                Ok(connection) => connection,
                Err(err) => {
                    error!(%err, "TLS handshake failed");
                    return;
                }
            };
            loop {
                let (send, recv) = match connection.accept_bi().await {
                    Ok(stream) => stream,
                    Err(muxtls::Error::ConnectionClosed) => break,
                    Err(err) => {
                        error!(%err, "accept_bi failed");
                        break;
                    }
                };

                tokio::spawn(async move {
                    if let Err(err) = run_echo(send, recv).await {
                        error!(%err, "echo stream failed");
                    }
                });
            }
        });
    }
}

async fn run_echo(send: muxtls::SendStream, recv: muxtls::RecvStream) -> muxtls::Result<()> {
    while let Some(chunk) = recv.read_chunk().await? {
        send.write_chunk(chunk).await?;
    }
    send.finish().await?;
    Ok(())
}
