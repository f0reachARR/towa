//! How the data plane is served: what one client can make the node hold (docs/design/
//! machine-ops.md, "同時の流れの上限").
//!
//! - A message is at most [`MESSAGE_MAX`]; the data in it at most `DATA_CHUNK_MAX` (checked by
//!   the handlers).
//! - The streaming calls (exec, file writes, ports) check their token from the headers before
//!   reading anything, and count against their machine from then on.
//! - The calls whose one message tonic decodes before the token can be checked are counted
//!   node-wide ([`PRE_AUTH_MAX`]); more are refused at once.
//! - At most [`MAX_CONNECTIONS`] connections, each with at most [`MAX_CONCURRENT_STREAMS`]
//!   streams.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use tonic::codegen::http;
use tonic::transport::server::{Connected, TcpConnectInfo};
use towa_node_proto::v1::data_server::SERVICE_NAME;
use towa_node_proto::v1::{ErrorDetail, ErrorKind};

/// The largest message of the data plane: an exec's start (its argv and environment) needs the
/// most; data travels in chunks of at most `DATA_CHUNK_MAX`.
pub const MESSAGE_MAX: usize = 1024 * 1024;
/// Connections served at once; more wait in the listen backlog.
pub const MAX_CONNECTIONS: usize = 1024;
/// Streams one connection may have open at once (HTTP/2 SETTINGS_MAX_CONCURRENT_STREAMS): room
/// for a client's two per-machine bounds over a few machines.
pub const MAX_CONCURRENT_STREAMS: u32 = 256;
/// Calls of the data plane being decoded before their token is checked, node-wide.
pub const PRE_AUTH_MAX: usize = 256;

/// The calls that read their token before any message: everything else is decoded first.
const AUTH_FIRST: &[&str] = &["Exec", "WriteFile", "ConnectPort"];

/// A server builder with the data plane's bounds: flow control, streams per connection, and the
/// count of calls decoded before their token is checked.
pub fn builder()
-> tonic::transport::Server<tower::layer::util::Stack<PreAuthLimit, tower::layer::util::Identity>> {
    // HTTP/2 flow control: a stream's window well under the connection's, so that streams
    // stalled on one connection (a forwarded port whose server stops reading, an exec whose
    // stdin is not read) leave the connection's window to its other streams.
    tonic::transport::Server::builder()
        .initial_stream_window_size(super::STREAM_WINDOW)
        .initial_connection_window_size(super::CONNECTION_WINDOW)
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
        .layer(PreAuthLimit::new(PRE_AUTH_MAX))
}

/// The connections `listener` accepts, at most `max` open at once. A failed accept (out of
/// file descriptors, say) is logged and tried again after a pause, rather than ending the
/// server.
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
            let item = Limited {
                stream,
                _permit: permit,
            };
            if tx.send(Ok(item)).await.is_err() {
                return;
            }
        }
    });
    ReceiverStream::new(rx)
}

/// The pause after a failed accept.
const ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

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

/// Whether a request of `path` is a data plane call whose message is decoded before its token
/// is checked.
fn decoded_before_auth(path: &str) -> bool {
    let Some(method) = path
        .strip_prefix('/')
        .and_then(|p| p.strip_prefix(SERVICE_NAME))
        .and_then(|p| p.strip_prefix('/'))
    else {
        return false;
    };
    !AUTH_FIRST.contains(&method)
}

/// Counts the data plane calls decoded before their token is checked, until their handler
/// answers; refuses more than its bound with NO_CAPACITY.
#[derive(Clone)]
pub struct PreAuthLimit {
    permits: Arc<Semaphore>,
}

impl PreAuthLimit {
    pub fn new(max: usize) -> Self {
        PreAuthLimit {
            permits: Arc::new(Semaphore::new(max)),
        }
    }
}

impl<S> tower::Layer<S> for PreAuthLimit {
    type Service = PreAuth<S>;
    fn layer(&self, inner: S) -> PreAuth<S> {
        PreAuth {
            inner,
            permits: self.permits.clone(),
        }
    }
}

#[derive(Clone)]
pub struct PreAuth<S> {
    inner: S,
    permits: Arc<Semaphore>,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl<S, B> tower::Service<http::Request<B>> for PreAuth<S>
where
    S: tower::Service<http::Request<B>>,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let permit = if decoded_before_auth(req.uri().path()) {
            match self.permits.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    let s: Status = ErrorDetail::new(
                        ErrorKind::NoCapacity,
                        "the node is reading too many calls at once; try again",
                    )
                    .into();
                    return Box::pin(async move { Err(Box::new(s) as BoxError) });
                }
            }
        } else {
            None
        };
        let fut = self.inner.call(req);
        Box::pin(async move {
            let r = fut.await.map_err(Into::into);
            drop(permit);
            r
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_data_calls_decoded_first_are_counted() {
        for m in ["ReadFile", "StatFile", "ListExecs", "SomethingNew"] {
            assert!(
                decoded_before_auth(&format!("/towa.node.v1.Data/{m}")),
                "{m}"
            );
        }
        for m in AUTH_FIRST {
            assert!(
                !decoded_before_auth(&format!("/towa.node.v1.Data/{m}")),
                "{m}"
            );
        }
        assert!(!decoded_before_auth("/towa.node.v1.Node/GetState"));
        assert!(!decoded_before_auth("/towa.node.v1.DataX/StatFile"));
    }
}
