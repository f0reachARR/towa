//! The guest agent, once a runtime class has a way to dial it: a connection, and the wait for
//! it to answer after a start.

use std::future::Future;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use towa_guest_proto::v1::HelloRequest;
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::v1::ErrorKind;

use super::{Failure, Result};

/// A connection to the guest agent, over the stream `dial` opens.
pub(crate) async fn channel<D, F>(dial: D) -> Result<Channel>
where
    D: Fn() -> F + Send + 'static,
    F: Future<Output = std::io::Result<UnixStream>> + Send + 'static,
{
    Endpoint::from_static("http://guest")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let dialing = dial();
            async move { dialing.await.map(TokioIo::new) }
        }))
        .await
        .map_err(|e| Failure::retry(ErrorKind::GuestUnreachable, format!("{e:?}")))
}

/// Waits up to `within` for the guest agent, reached through `connect`, to answer Hello as
/// machine `machine_id`, with its `hostname` (empty: left as it is). After each attempt that
/// fails, `ended` may give up early (the machine is gone).
pub(crate) async fn wait_for_agent<C, F>(
    within: Duration,
    (machine_id, hostname): (&str, &str),
    connect: C,
    ended: impl Fn() -> Option<Failure>,
) -> Result<()>
where
    C: Fn() -> F,
    F: Future<Output = Result<Channel>>,
{
    let deadline = tokio::time::Instant::now() + within;
    let mut last = String::new();
    while tokio::time::Instant::now() < deadline {
        match connect().await {
            Ok(ch) => {
                let mut client = GuestClient::new(ch);
                let hello = client.hello(HelloRequest {
                    machine_id: machine_id.into(),
                    hostname: hostname.into(),
                });
                match tokio::time::timeout(Duration::from_secs(2), hello).await {
                    Ok(Ok(_)) => return Ok(()),
                    Ok(Err(e)) => last = e.to_string(),
                    Err(_) => last = "hello timed out".into(),
                }
            }
            Err(e) => last = e.detail.message,
        }
        if let Some(f) = ended() {
            return Err(f);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(Failure::retry(
        ErrorKind::GuestUnreachable,
        format!("the guest agent did not answer: {last}"),
    ))
}
