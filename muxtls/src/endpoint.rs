use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::{debug, info, instrument};

use crate::config::{ClientConfig, ServerConfig};
use crate::connection::{Connection, ConnectionTimers};
use crate::error::{Error, Result};
use crate::limits::Limits;

/// Future returned by [`Endpoint::connect`].
pub struct Connecting {
    inner: Pin<Box<dyn Future<Output = Result<Connection>> + Send + 'static>>,
}

impl Future for Connecting {
    type Output = Result<Connection>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

/// Network endpoint used to initiate or accept muxtls connections.
pub struct Endpoint {
    inner: EndpointInner,
    limits: Limits,
    handshake_timeout: Duration,
    timers: ConnectionTimers,
}

enum EndpointInner {
    Client {
        config: ClientConfig,
    },
    Server {
        listener: TcpListener,
        config: ServerConfig,
    },
}

impl Endpoint {
    const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

    /// Creates a client endpoint.
    pub fn client(config: ClientConfig) -> Self {
        Self {
            inner: EndpointInner::Client { config },
            limits: Limits::default(),
            handshake_timeout: Self::DEFAULT_HANDSHAKE_TIMEOUT,
            timers: ConnectionTimers::default(),
        }
    }

    /// Binds and creates a server endpoint.
    pub async fn server(addr: impl ToSocketAddrs, config: ServerConfig) -> Result<Self> {
        Ok(Self::from_listener(TcpListener::bind(addr).await?, config))
    }

    /// Adopts a listener with caller-selected socket options or port.
    pub fn from_listener(listener: TcpListener, config: ServerConfig) -> Self {
        Self {
            inner: EndpointInner::Server { listener, config },
            limits: Limits::default(),
            handshake_timeout: Self::DEFAULT_HANDSHAKE_TIMEOUT,
            timers: ConnectionTimers::default(),
        }
    }

    /// Overrides default limits for newly created connections.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the timeout for TCP/TLS connection establishment.
    ///
    /// For clients this bounds both TCP connect and the TLS handshake. For
    /// servers it bounds the TLS handshake after TCP accept.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Bounds the wait for the first complete SETTINGS frame after TLS.
    ///
    /// The default is ten seconds. A shorter idle timeout takes precedence.
    /// This timer runs in the connection reader, independently of the TLS
    /// handshake timer. A timeout closes the connection and wakes waiters.
    pub fn with_settings_timeout(mut self, timeout: Duration) -> Self {
        self.timers.settings_timeout = timeout;
        self
    }

    /// Sends a `PING` frame at the configured interval on new connections.
    ///
    /// Keepalive is disabled by default. Any received frame, including `PING`,
    /// counts as activity for [`Endpoint::with_idle_timeout`].
    pub fn with_keepalive_interval(mut self, interval: Duration) -> Self {
        self.timers.keepalive_interval = Some(interval);
        self
    }

    /// Closes new connections when no frame is received for this duration.
    ///
    /// The idle timeout is disabled by default. When keepalive is enabled on
    /// both peers, this duration should be comfortably longer than the
    /// keepalive interval.
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.timers.idle_timeout = Some(timeout);
        self
    }

    /// Returns local address if this endpoint is a server endpoint.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        match &self.inner {
            EndpointInner::Server { listener, .. } => Ok(listener.local_addr()?),
            EndpointInner::Client { .. } => Err(Error::EndpointRole(
                "local_addr is only available on server endpoints",
            )),
        }
    }

    /// Starts connecting to a remote server.
    #[instrument(skip(self), level = "info")]
    pub fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Connecting> {
        self.connect_with(addr, server_name, TcpStream::connect(addr))
    }

    /// Negotiates TLS on a connected stream. The caller bounds the TCP
    /// dial. Server identity is still checked against the supplied name.
    pub fn connect_from(&self, socket: TcpStream, server_name: &str) -> Result<Connecting> {
        self.connect_with(
            socket.peer_addr()?,
            server_name,
            std::future::ready(Ok(socket)),
        )
    }

    fn connect_with(
        &self,
        addr: SocketAddr,
        server_name: &str,
        dial: impl Future<Output = std::io::Result<TcpStream>> + Send + 'static,
    ) -> Result<Connecting> {
        let EndpointInner::Client { config } = &self.inner else {
            return Err(Error::EndpointRole(
                "connect is only available on client endpoints",
            ));
        };

        let cfg = config.clone();
        let limits = self.limits.clone();
        limits.validate()?;
        self.validate_connection_policy()?;
        let handshake_timeout = self.handshake_timeout;
        let timers = self.timers;
        let server_name = ClientConfig::server_name(server_name);
        let fut = async move {
            let server_name = server_name?;
            let tls = tokio::time::timeout(handshake_timeout, async {
                let tcp = dial.await?;
                tcp.set_nodelay(true)?;

                let connector = TlsConnector::from(cfg.inner.clone());
                connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| Error::TlsHandshake(e.to_string()))
            })
            .await
            .map_err(|_| Error::Timeout("connection establishment"))??;
            if tls.get_ref().1.alpn_protocol() != Some(cfg.inner.alpn_protocols[0].as_slice()) {
                return Err(Error::TlsHandshake(
                    "peer did not negotiate the required ALPN".to_owned(),
                ));
            }

            info!(remote = %addr, "client connection established");
            let peer_certificates = tls.get_ref().1.peer_certificates().map(<[_]>::to_vec);
            Connection::new(tls, limits, true, peer_certificates, timers)
        };

        Ok(Connecting {
            inner: Box::pin(fut),
        })
    }

    /// Accepts and handshakes one incoming connection.
    ///
    /// A production accept loop should run multiple calls concurrently so one
    /// slow TLS peer cannot delay acceptance of unrelated connections.
    #[instrument(skip(self), level = "info")]
    pub async fn accept(&self) -> Result<Connection> {
        let (socket, _) = self.accept_tcp().await?;
        self.accept_from(socket).await
    }

    /// Accepts one raw TCP socket without reading any bytes. Check the
    /// source address and reserve capacity before calling [Self::accept_from].
    /// Drop the socket to reject a peer. No identity has been verified yet.
    pub async fn accept_tcp(&self) -> Result<(TcpStream, SocketAddr)> {
        let EndpointInner::Server { listener, .. } = &self.inner else {
            return Err(Error::EndpointRole("accept_tcp requires a server endpoint"));
        };
        self.limits.validate()?;
        self.validate_connection_policy()?;
        Ok(listener.accept().await?)
    }

    /// Performs the configured server handshake on an admitted TCP stream.
    /// The stream must still contain the entire ClientHello. Cancellation
    /// closes the socket. Time spent in admission is outside the TLS timeout.
    pub async fn accept_from(&self, tcp: TcpStream) -> Result<Connection> {
        let EndpointInner::Server { config, .. } = &self.inner else {
            return Err(Error::EndpointRole(
                "accept_from requires a server endpoint",
            ));
        };
        self.limits.validate()?;
        self.validate_connection_policy()?;
        let peer = tcp.peer_addr()?;
        tcp.set_nodelay(true)?;

        let acceptor = TlsAcceptor::from(config.inner.clone());
        let tls = tokio::time::timeout(self.handshake_timeout, acceptor.accept(tcp))
            .await
            .map_err(|_| Error::Timeout("TLS handshake"))?
            .map_err(|e| Error::TlsHandshake(e.to_string()))?;
        if tls.get_ref().1.alpn_protocol() != Some(config.inner.alpn_protocols[0].as_slice()) {
            return Err(Error::TlsHandshake(
                "peer did not negotiate the required ALPN".to_owned(),
            ));
        }

        debug!(remote = %peer, "server accepted connection");
        let peer_certificates = tls.get_ref().1.peer_certificates().map(<[_]>::to_vec);
        Connection::new(
            tls,
            self.limits.clone(),
            false,
            peer_certificates,
            self.timers,
        )
    }

    fn validate_connection_policy(&self) -> Result<()> {
        for (name, value) in [
            ("handshake timeout", Some(self.handshake_timeout)),
            ("SETTINGS timeout", Some(self.timers.settings_timeout)),
            ("keepalive interval", self.timers.keepalive_interval),
            ("idle timeout", self.timers.idle_timeout),
        ] {
            if let Some(value) = value
                && (value.is_zero() || tokio::time::Instant::now().checked_add(value).is_none())
            {
                return Err(Error::Config(format!(
                    "{name} must be positive and representable by the monotonic clock"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_timeouts_are_rejected_before_connecting() {
        let (_, cert) = crate::ServerConfig::self_signed_for_localhost().unwrap();
        let config = ClientConfig::with_custom_roots(vec![cert]).unwrap();
        for endpoint in [
            Endpoint::client(config.clone()).with_handshake_timeout(Duration::ZERO),
            Endpoint::client(config.clone()).with_settings_timeout(Duration::ZERO),
            Endpoint::client(config.clone()).with_keepalive_interval(Duration::MAX),
            Endpoint::client(config).with_idle_timeout(Duration::ZERO),
        ] {
            assert!(endpoint.validate_connection_policy().is_err());
        }
    }
}
