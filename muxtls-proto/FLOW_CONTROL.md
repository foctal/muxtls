# Flow control in muxtls/1

## Credit accounting

[`SETTINGS`, `MAX_DATA`, and `MAX_STREAM_DATA`](PROTOCOL.md#frame-types)
advertise absolute payload limits. Each sending direction tracks the payload
sent on each stream and on the connection, including retired streams. It may
send DATA only within both limits. Control frames and empty FINs consume no
credit. Credit updates can cross FIN or RESET in transit. A receiver ignores
updates for retired streams and rejects updates for streams that have never
been opened.

Queued payload spends credit when selected for transmission. A sender splits
it to fit the available credit and the peer's maximum frame size. FIN follows
earlier DATA. RESET discards unscheduled DATA and may replace an undispatched
FIN. Bytes already dispatched remain charged.

An endpoint that discards a receive direction sends STOP_SENDING if the peer
can still send. It stops issuing stream credit and returns connection capacity
for discarded bytes, including previously authorized DATA that arrives later.
The peer discards unscheduled payload and sends RESET unless it already
dispatched FIN or RESET.

## Receive windows

The Rust runtime retains receive capacity until an application reads or
discards the bytes. A partial read releases only the bytes copied. The next
absolute limit is the number of consumed bytes plus the configured window,
saturating at `2^62 - 1`. At that lifetime limit, further payload requires a
new connection.

Updates normally follow consumption of at least half a window. When the peer
has exhausted the advertised limit, any freed capacity triggers an update.
The final update to `2^62 - 1` can also be smaller than half a window.

## Buffering and scheduling

`Limits` bounds open streams, queued frame counts, frame size, and buffered
payload per stream and connection. Each stream can queue up to
`max_queued_outbound_frames / max_open_streams` chunks. The control queue
requires at least `3 * max_open_streams + 2` slots. Window updates are
coalesced separately. The receiver combines small payloads into pages of up
to 16 KiB. Small pages grow on demand. Chunk boundaries carry no
application-level meaning. The writer groups up to 16 eligible frames
without waiting for more data. Each frame retains its own length prefix
and spends credit independently.

The writer rotates among streams with available credit. One stalled stream
can exhaust a shared connection window if the two windows are the same size.
Leaving capacity for other streams allows them to progress. All streams
share TCP's head-of-line blocking.

## Rust stream and connection lifecycle

Each direction uses either chunk operations or Tokio I/O traits. Finish
chunk writes with `SendStream::finish` and trait writes with
`AsyncWriteExt::shutdown`. Flushing publishes buffered writes to the
connection queue. Dropping an unfinished send half resets its direction and
can discard queued data. Dropping a receive half or receiving RESET
releases unread data, including the remainder of a partial read. A
normal FIN preserves unread data.

Cancelling `open_bi` before it returns does not consume an ID or publish an
OPEN. Cancelling `accept_bi` leaves the next stream available. Cancelling a
pending read leaves its data available.

`Connection::close` starts graceful shutdown. The writer drains queued
frames before sending CONNECTION_CLOSE. If the transport or peer credit
blocks progress, `Limits::drain_timeout` bounds the drain (default five
seconds, maximum one hour). Dropping the last connection handle also starts
a graceful shutdown. Use `abort` for immediate termination and `wait_closed`
to wait for transport release. A retained receive half can still read data
and FIN accepted before shutdown.
