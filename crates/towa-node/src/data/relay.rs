//! The relays between a client's stream and the guest's: each keeps how its stream ends (a
//! clean end, an error for the client, or a client gone).

use tokio::sync::{mpsc, oneshot};
use tonic::{Status, Streaming};
use towa_guest_proto::v1 as guest;
use towa_node_proto::v1::{
    ExecRequest, PortEof, PortOpened, PortRequest, PortResponse, WriteFileRequest, exec_request,
    port_request, port_response, write_file_request,
};

use super::admit::{Open, check_chunk, invalid};
use super::convert::{from_guest, guest_request};

/// The guest's response stream to the client's (`tx`), as `map` turns each message (none: skipped),
/// until the guest's ends, it breaks (its error, then the end) or the client goes away (then
/// the guest call is dropped too). `guards` live as long as the relay.
pub(super) fn down<G, N>(
    mut from: Streaming<G>,
    map: impl Fn(G) -> Option<N> + Send + 'static,
    tx: mpsc::Sender<Result<N, Status>>,
    guards: impl Send + 'static,
) where
    G: Send + 'static,
    N: Send + 'static,
{
    tokio::spawn(async move {
        let _guards = guards;
        loop {
            let next = tokio::select! {
                m = from.message() => m,
                _ = tx.closed() => return,
            };
            let item = match next {
                Ok(Some(m)) => match map(m) {
                    Some(n) => Ok(n),
                    None => continue,
                },
                Ok(None) => return,
                Err(s) => Err(from_guest(s)),
            };
            let last = item.is_err();
            if tx.send(item).await.is_err() || last {
                return;
            }
        }
    });
}

/// An exec's input after its first message, to the guest, until the client's side ends (passed
/// on as the end of ours, which the guest does not take as the end of the exec) or `done`
/// fires (the output ended). A start, an attach or too much stdin ends the response with an
/// error through `errors` (a weak sender: the input does not keep the response open).
pub(super) async fn exec_up<T: Send + 'static>(
    mut input: Streaming<ExecRequest>,
    to_guest: mpsc::Sender<guest::ExecRequest>,
    errors: mpsc::WeakSender<Result<T, Status>>,
    mut done: oneshot::Receiver<()>,
) {
    loop {
        let msg = tokio::select! {
            m = input.message() => m,
            _ = &mut done => return,
        };
        let Ok(Some(msg)) = msg else { return };
        match msg.msg {
            Some(exec_request::Msg::Start(_) | exec_request::Msg::Attach(_)) => {
                refuse(&errors, invalid("start or attach after the first message")).await;
                return;
            }
            Some(exec_request::Msg::Stdin(d)) => {
                if let Err(e) = check_chunk(d.len()) {
                    refuse(&errors, e).await;
                    return;
                }
                let m = guest_request(exec_request::Msg::Stdin(d));
                if to_guest.send(m).await.is_err() {
                    return;
                }
            }
            Some(m) => {
                if to_guest.send(guest_request(m)).await.is_err() {
                    return;
                }
            }
            None => {}
        }
    }
}

/// Ends a response with `e`, if it is still open.
async fn refuse<T>(errors: &mpsc::WeakSender<Result<T, Status>>, e: Status) {
    if let Some(tx) = errors.upgrade() {
        tx.send(Err(e)).await.ok();
    }
}

/// A file's chunks after its header, to the guest. Only the clean end of the client's side
/// ends the guest's (the sender comes back to be dropped); on a broken input, a header again or
/// too much at once, the sender comes back with the error, so that the guest call is cancelled
/// before the guest could see a clean end, and it keeps nothing.
pub(super) async fn write_up(
    mut input: Streaming<WriteFileRequest>,
    tx: mpsc::Sender<guest::WriteFileRequest>,
) -> Result<mpsc::Sender<guest::WriteFileRequest>, (Status, mpsc::Sender<guest::WriteFileRequest>)>
{
    loop {
        match input.message().await {
            Ok(Some(WriteFileRequest {
                msg: Some(write_file_request::Msg::Data(d)),
            })) => {
                if let Err(e) = check_chunk(d.len()) {
                    return Err((e, tx));
                }
                let m = guest::WriteFileRequest {
                    msg: Some(guest::write_file_request::Msg::Data(d)),
                };
                if tx.send(m).await.is_err() {
                    return Ok(tx);
                }
            }
            Ok(Some(WriteFileRequest {
                msg: Some(write_file_request::Msg::Header(_)),
            })) => return Err((invalid("a header after the first message"), tx)),
            Ok(Some(_)) => {}
            Ok(None) => return Ok(tx),
            Err(s) => return Err((s, tx)),
        }
    }
}

/// Why one direction of a forwarded port stopped short: an error for the client, or none when
/// the client is gone.
type Stop = Option<Status>;

/// The client's side to the guest's, until `close_write` (passed on). The client's side ending
/// without it means the client went away: the guest call is dropped, and the guest, which also
/// sees no `close_write`, drops its connection.
async fn port_up(
    mut input: Streaming<PortRequest>,
    to_guest: mpsc::Sender<guest::PortRequest>,
) -> Result<(), Stop> {
    use guest::port_request::Msg as G;
    loop {
        let m = match input.message().await {
            Ok(Some(PortRequest { msg: Some(m) })) => m,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return Err(None),
        };
        let (m, last) = match m {
            port_request::Msg::Data(d) => {
                check_chunk(d.len()).map_err(Some)?;
                (G::Data(d), false)
            }
            port_request::Msg::CloseWrite(_) => (G::CloseWrite(guest::PortCloseWrite {}), true),
            port_request::Msg::Open(_) => {
                return Err(Some(invalid("open after the first message")));
            }
        };
        // A guest call that ended is reported by the other direction: this one ends without an
        // error of its own, so that the guest's status reaches the client.
        if to_guest
            .send(guest::PortRequest { msg: Some(m) })
            .await
            .is_err()
        {
            return Ok(());
        }
        if last {
            return Ok(());
        }
    }
}

/// The guest's side to the client's, until the guest's ends: it ends cleanly once both
/// directions have.
async fn port_down(
    mut from: Streaming<guest::PortResponse>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
) -> Result<(), Stop> {
    use guest::port_response::Msg as G;
    loop {
        let r = match from.message().await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(s) => return Err(Some(from_guest(s))),
        };
        let msg = match r.msg {
            Some(G::Opened(_)) => port_response::Msg::Opened(PortOpened {}),
            Some(G::Data(d)) => port_response::Msg::Data(d),
            Some(G::Eof(_)) => port_response::Msg::Eof(PortEof {}),
            None => continue,
        };
        if tx.send(Ok(PortResponse { msg: Some(msg) })).await.is_err() {
            return Err(None);
        }
    }
}

/// Relays a forwarded port's streams both ways until both ended, one broke, or the client went
/// away; the stream stays counted against its machine until then.
pub(super) async fn port(
    input: Streaming<PortRequest>,
    to_guest: mpsc::Sender<guest::PortRequest>,
    from: Streaming<guest::PortResponse>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
    opened: Open,
) {
    let _opened = opened;
    let both = async { tokio::try_join!(port_up(input, to_guest), port_down(from, tx.clone())) };
    let stop = tokio::select! {
        r = both => r.err().flatten(),
        _ = tx.closed() => None,
    };
    if let Some(s) = stop {
        tx.send(Err(s)).await.ok();
    }
}
