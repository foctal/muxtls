use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::connection::{ConnectionShared, InboundChunk, StreamState};
use crate::error::{Error, Result};

type WriteFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;

/// Writable half of a bidirectional stream.
///
/// Use either chunk writes with [`Self::finish`] or [`AsyncWrite`] with
/// [`shutdown`](tokio::io::AsyncWriteExt::shutdown). Mixing the two APIs returns
/// an error. Flushing moves buffered bytes into the connection queue. Dropping
/// an unfinished stream can discard queued bytes and resets the send direction.
pub struct SendStream {
    pub(crate) stream_id: u64,
    pub(crate) state: std::sync::Arc<StreamState>,
    pub(crate) shared: std::sync::Arc<ConnectionShared>,
    write_fut: Option<WriteFuture>,
    shutdown_fut: Option<WriteFuture>,
    shutdown_complete: bool,
}

/// Readable half of a bidirectional stream.
///
/// A direction selects chunk reads or AsyncRead on first use. Mixing these
/// APIs returns an error. Unread bytes remain in the receive queue until
/// consumed or discarded. A peer reset discards them and subsequent Tokio
/// reads report [`io::ErrorKind::ConnectionReset`] with [`Error::StreamReset`].
pub struct RecvStream {
    pub(crate) stream_id: u64,
    pub(crate) state: std::sync::Arc<StreamState>,
    pub(crate) shared: std::sync::Arc<ConnectionShared>,
    eof: bool,
}

impl SendStream {
    pub(crate) fn new(
        stream_id: u64,
        state: std::sync::Arc<StreamState>,
        shared: std::sync::Arc<ConnectionShared>,
    ) -> Self {
        Self {
            stream_id,
            state,
            shared,
            write_fut: None,
            shutdown_fut: None,
            shutdown_complete: false,
        }
    }

    /// Returns the stream identifier.
    pub fn id(&self) -> u64 {
        self.stream_id
    }

    /// Writes one chunk to this stream.
    ///
    /// The call applies per-stream and per-connection backpressure. Chunks larger
    /// than the stream byte budget are rejected instead of waiting indefinitely.
    pub fn write_chunk(&self, chunk: Bytes) -> impl Future<Output = Result<()>> + Send + '_ {
        let shared = self.shared.clone();
        let state = self.state.clone();
        let stream_id = self.stream_id;
        async move {
            select_mode(&state.send_mode, 1)?;
            shared
                .send_stream_chunk(stream_id, &state, chunk, false)
                .await
        }
    }

    /// Sends a FIN for this stream.
    pub fn finish(&self) -> impl Future<Output = Result<()>> + Send + '_ {
        let shared = self.shared.clone();
        let state = self.state.clone();
        let stream_id = self.stream_id;
        async move {
            select_mode(&state.send_mode, 1)?;
            shared
                .send_stream_chunk(stream_id, &state, Bytes::new(), true)
                .await
        }
    }

    /// Abruptly resets this stream with an application-defined code.
    pub fn reset(&self, error_code: u64) -> impl Future<Output = Result<()>> + Send + '_ {
        let shared = self.shared.clone();
        let state = self.state.clone();
        let stream_id = self.stream_id;
        async move { shared.reset_stream(stream_id, &state, error_code).await }
    }
}

impl RecvStream {
    pub(crate) fn new(
        stream_id: u64,
        state: std::sync::Arc<StreamState>,
        shared: std::sync::Arc<ConnectionShared>,
    ) -> Self {
        Self {
            stream_id,
            state,
            shared,
            eof: false,
        }
    }

    /// Returns the stream identifier.
    pub fn id(&self) -> u64 {
        self.stream_id
    }

    /// Reads the next available byte chunk. Boundaries may differ from writes.
    ///
    /// Returns `Ok(None)` when the peer has finished the stream.
    pub fn read_chunk(&self) -> impl Future<Output = Result<Option<Bytes>>> + Send + '_ {
        let state = self.state.clone();
        async move {
            select_mode(&state.recv_mode, 1)?;
            Ok(state.read_chunk().await?.map(InboundChunk::into_bytes))
        }
    }
}

impl Drop for SendStream {
    fn drop(&mut self) {
        if self
            .state
            .send_terminal
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        self.state
            .send_dropped
            .store(true, std::sync::atomic::Ordering::Release);
        self.shared.drop_notify.notify_one();
    }
}

impl Drop for RecvStream {
    fn drop(&mut self) {
        self.state.discard_inbound();
        if self
            .state
            .recv_terminal
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        self.state
            .recv_dropped
            .store(true, std::sync::atomic::Ordering::Release);
        self.shared.drop_notify.notify_one();
    }
}

impl AsyncWrite for SendStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Err(error) = select_mode(&this.state.send_mode, 2) {
            return Poll::Ready(Err(to_io_error(error)));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        if this.shared.ensure_open().is_err()
            || this
                .state
                .send_terminal
                .load(std::sync::atomic::Ordering::Acquire)
            || this.shutdown_fut.is_some()
            || this.shutdown_complete
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream already shut down",
            )));
        }

        // A previous call already reported its owned chunk as accepted. Drain
        // it before accepting bytes from this call, whose buffer may differ.
        match Pin::new(&mut *this).poll_flush(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => {}
        }
        let max_payload = this.shared.max_stream_payload(this.stream_id);
        if max_payload == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max frame size cannot encode stream data",
            )));
        }
        let chunk = Bytes::copy_from_slice(&buf[..buf.len().min(max_payload)]);
        let written = chunk.len();
        let shared = this.shared.clone();
        let state = this.state.clone();
        let stream_id = this.stream_id;
        this.write_fut = Some(Box::pin(async move {
            shared
                .send_stream_chunk(stream_id, &state, chunk, false)
                .await
        }));
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Err(error) = select_mode(&this.state.send_mode, 2) {
            return Poll::Ready(Err(to_io_error(error)));
        }
        if let Some(fut) = this.write_fut.as_mut() {
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {
                    this.write_fut = None;
                }
                Poll::Ready(Err(err)) => {
                    this.write_fut = None;
                    return Poll::Ready(Err(to_io_error(err)));
                }
                Poll::Pending => return Poll::Pending,
            }
        }

        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Err(error) = select_mode(&this.state.send_mode, 2) {
            return Poll::Ready(Err(to_io_error(error)));
        }
        if this.shutdown_complete {
            return Poll::Ready(Ok(()));
        }

        if let Some(fut) = this.write_fut.as_mut() {
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {
                    this.write_fut = None;
                }
                Poll::Ready(Err(err)) => {
                    this.write_fut = None;
                    return Poll::Ready(Err(to_io_error(err)));
                }
                Poll::Pending => return Poll::Pending,
            }
        }

        if this.shutdown_fut.is_none() {
            let shared = this.shared.clone();
            let state = this.state.clone();
            let stream_id = this.stream_id;
            this.shutdown_fut = Some(Box::pin(async move {
                shared
                    .send_stream_chunk(stream_id, &state, Bytes::new(), true)
                    .await
            }));
        }

        let fut = this.shutdown_fut.as_mut().expect("shutdown future exists");
        match fut.as_mut().poll(cx) {
            Poll::Ready(Ok(())) => {
                this.shutdown_fut = None;
                this.shutdown_complete = true;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => {
                this.shutdown_fut = None;
                Poll::Ready(Err(to_io_error(err)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for RecvStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Err(error) = select_mode(&this.state.recv_mode, 2) {
            return Poll::Ready(Err(to_io_error(error)));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        if this.eof {
            return Poll::Ready(Ok(()));
        }
        match this.state.poll_read(cx, buf) {
            Poll::Ready(Ok(eof)) => {
                this.eof = eof;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(to_io_error(error))),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn to_io_error(err: Error) -> io::Error {
    let kind = match err {
        Error::StreamReset(_) => io::ErrorKind::ConnectionReset,
        Error::ConnectionClosed => io::ErrorKind::BrokenPipe,
        Error::Timeout(_) => io::ErrorKind::TimedOut,
        Error::Io(error) => return error,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, err)
}

fn select_mode(mode: &std::sync::atomic::AtomicUsize, requested: usize) -> Result<()> {
    use std::sync::atomic::Ordering;
    if mode.load(Ordering::Acquire) == requested {
        return Ok(());
    }
    match mode.compare_exchange(0, requested, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Ok(()),
        Err(existing) if existing == requested => Ok(()),
        Err(_) => Err(Error::Protocol(
            "cannot mix chunk and AsyncRead/AsyncWrite APIs on a stream direction".to_owned(),
        )),
    }
}
