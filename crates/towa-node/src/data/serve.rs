//! How the data plane is served: what one client can make the node hold (docs/design/
//! machine-ops.md, "同時の流れの上限").
//!
//! - A message is at most [`MESSAGE_MAX`]; the data in it at most `DATA_CHUNK_MAX` (checked by
//!   the handlers).
//! - Every call's token is checked, and the call counted against the token's machine, from its
//!   headers ([`super::AdmitLayer`]): a call without a good token holds nothing and is read no
//!   further.
//! - At most [`MAX_CONNECTIONS`] connections, each with at most [`MAX_CONCURRENT_STREAMS`]
//!   streams. A connection that sends nothing within [`FIRST_BYTES`] is closed; one whose peer
//!   stops answering HTTP/2 pings is closed too.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::server::{Connected, TcpConnectInfo};

use super::AdmitLayer;

/// The largest message of the data plane: an exec's start (its argv and environment) needs the
/// most; data travels in chunks of at most `DATA_CHUNK_MAX`.
pub const MESSAGE_MAX: usize = 1024 * 1024;
/// Connections served at once; more wait in the listen backlog. The CLI opens one per
/// forwarded TCP connection: room for many machines' 64 forwards each. Each takes a file
/// descriptor (towa-node raises its limit to the hard limit at start).
pub const MAX_CONNECTIONS: usize = 4096;
/// Streams one connection may have open at once (HTTP/2 SETTINGS_MAX_CONCURRENT_STREAMS): room
/// for a client's two per-machine bounds over a few machines.
pub const MAX_CONCURRENT_STREAMS: u32 = 256;
/// How long an accepted connection may stay silent before it is closed.
pub const FIRST_BYTES: Duration = Duration::from_secs(10);
/// HTTP/2 pings on an idle connection, and how long the peer has to answer one.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// The pause after a failed accept.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// A server builder with the data plane's bounds: flow control, streams per connection,
/// keepalive, and `admission` (from [`super::DataService::admission`]).
pub fn builder(
    admission: AdmitLayer,
) -> tonic::transport::Server<tower::layer::util::Stack<AdmitLayer, tower::layer::util::Identity>> {
    // HTTP/2 flow control: a stream's window well under the connection's, so that streams
    // stalled on one connection (a forwarded port whose server stops reading, an exec whose
    // stdin is not read) leave the connection's window to its other streams.
    tonic::transport::Server::builder()
        .initial_stream_window_size(super::STREAM_WINDOW)
        .initial_connection_window_size(super::CONNECTION_WINDOW)
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .layer(admission)
}

/// The connections `listener` accepts, at most `max` open at once, each handed on once it
/// sends its first bytes (within [`FIRST_BYTES`], or closed). A failed accept (out of file
/// descriptors, say) is logged and tried again after a pause, rather than ending the server.
pub fn incoming(listener: TcpListener, max: usize) -> ReceiverStream<std::io::Result<Limited>> {
    let (tx, rx) = mpsc::channel(1);
    let permits = Arc::new(Semaphore::new(max));
    tokio::spawn(async move {
        loop {
            let Ok(permit) = permits.clone().acquire_owned().await else {
                return;
            };
            let accepted = tokio::select! {
                a = listener.accept() => a,
                _ = tx.closed() => return,
            };
            let stream = match accepted {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!(error = %e, "data plane: accepting a connection");
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                    continue;
                }
            };
            // Interactive output (a shell) goes out at once.
            stream.set_nodelay(true).ok();
            let tx = tx.clone();
            tokio::spawn(async move {
                if tokio::time::timeout(FIRST_BYTES, stream.readable())
                    .await
                    .is_ok_and(|r| r.is_ok())
                {
                    let item = Limited {
                        stream,
                        _permit: permit,
                    };
                    tx.send(Ok(item)).await.ok();
                }
            });
        }
    });
    ReceiverStream::new(rx)
}

/// An accepted connection, counted until it closes.
pub struct Limited {
    stream: TcpStream,
    _permit: OwnedSemaphorePermit,
}

impl Connected for Limited {
    type ConnectInfo = TcpConnectInfo;
    fn connect_info(&self) -> TcpConnectInfo {
        self.stream.connect_info()
    }
}

impl AsyncRead for Limited {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Limited {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}
