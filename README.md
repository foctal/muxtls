# muxtls

`muxtls` multiplexes bidirectional streams over a single TLS/TCP connection
using Tokio and rustls. Streams have independent send and receive directions,
with flow control and buffer limits at both stream and connection level.

```toml
[dependencies]
muxtls = "0.5"
```

Create a client or server with `Endpoint`. Use `Connection::open_bi` to open
a stream and `Connection::accept_bi` to accept one. Keep a connection handle
alive while using its streams. Each direction supports either chunk operations
or Tokio's `AsyncRead` and `AsyncWrite` traits. Use `finish` or
`AsyncWriteExt::shutdown` to finish sending. See the [API documentation](https://docs.rs/muxtls).

## Echo example

From a trusted working directory, start the server in one terminal.

```console
cargo run -p muxtls --example echo_server
```

In a second terminal in the same directory, run the exact client command
printed by the server. The server creates a fresh `muxtls-echo-<pid>.der`
public certificate and keeps its private key in memory. The client checks
the certificate against that file and verifies the name `localhost`. Delete
the DER file when you finish. Never trust a certificate obtained over an
unauthenticated connection.

For deployed services, load the server certificate and key with
`ServerConfig::from_pem_files`. Configure
clients with native roots, explicit custom roots, or the optional
`platform-verifier` feature for platform certificate verification.

For mutual TLS, configure trusted client roots with
`ServerConfig::from_der_with_client_auth` and supply a client identity using
a `ClientConfig` constructor ending in `_and_client_auth`.
`Connection::peer_identity` exposes the certificate chain from the handshake.

## Protocol

By default, peers negotiate `muxtls/1` through TLS ALPN. The `muxtls-proto` crate provides
the transport-independent codec. The [wire specification](https://github.com/foctal/muxtls/blob/main/muxtls-proto/PROTOCOL.md)
defines framing and stream lifecycle. See also the [flow-control rules](https://github.com/foctal/muxtls/blob/main/muxtls-proto/FLOW_CONTROL.md)
and [conformance vectors](https://github.com/foctal/muxtls/blob/main/muxtls-proto/test-vectors/v1.json).

## Admission before TLS

Use `Endpoint::from_listener` for a pre-bound Tokio listener. On a server,
`accept_tcp` returns a raw socket and its observed source address.
Reserve global and per-source capacity before spawning a bounded task that
calls `accept_from`. Drop rejected sockets immediately. Limit time spent in the
admission queue separately. The handshake timer starts when the handshake
future runs. Check the verified peer identity after TLS before authorizing
application work. `Endpoint::accept` combines both stages.

Clients can pass an already connected Tokio socket to `connect_from`.
Bound the initial dial separately and use the authenticated service name
even when dialing a numeric address.

Built-in configurations explicitly select TLS 1.3, including when another
dependency enables older protocol versions in rustls. Custom configurations
retain the caller's certificate and protocol policy. Both custom constructors
reject TLS early data. Set one service-specific ALPN before wrapping rustls.

## Timeouts and backpressure

The TCP/TLS handshake has a ten-second default deadline. After TLS completes,
the connection reader allows ten seconds for the first complete SETTINGS
frame. Configure these deadlines independently with `with_handshake_timeout`
and `with_settings_timeout`. A shorter `with_idle_timeout` also bounds the
first frame. After SETTINGS, idle timeout and keepalive are opt-in. Set an
application deadline for authentication and request handling even when
keepalive is enabled.

Use `Limits` to bound stream counts, frame sizes and queued payload per
connection. Budget separately for TLS and socket buffers, framing, and
application-owned data. With Tokio I/O, call `flush` before waiting for a
reply or `shutdown` to finish the send direction. A peer reset discards
unread bytes, including partially read chunks. Tokio reads then return
`ConnectionReset` with the original `muxtls::Error::StreamReset` code.

`Connection::close` rejects new and blocked writes while draining queued
frames. Call `wait_closed` to wait for transport release. Use `abort` when
no drain is desired. Remote close text is omitted from tracing. Avoid
including secrets in close reasons, which are sent to the peer.

## License

Licensed under either the [MIT license](https://github.com/foctal/muxtls/blob/main/LICENSE-MIT) or the [Apache License, Version 2.0](https://github.com/foctal/muxtls/blob/main/LICENSE-APACHE), at your option.
