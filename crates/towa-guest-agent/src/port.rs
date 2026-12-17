//! ConnectPort: one TCP connection to a port on the guest's loopback, relayed both ways with
//! each direction's end passed on as a half-close (docs/design/machine-ops.md).
//!
//! Only the loopback: the protocol carries a port and no address, so the agent cannot be made
//! to reach anything the machine's own network reaches.
//!
//! Only `close_write` shuts the connection's writing side (a FIN). Any other end (the client
//! gone, an error, the agent letting go of its connections) resets the connection, so that a
//! server reading to its EOF does not take a cut upload for a whole one.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};
use tonic::{Status, Streaming};
use towa_guest_proto::v1::{
    ErrorDetail, ErrorKind, PortEof, PortOpened, PortRequest, PortResponse, port_request,
    port_response,
};

/// The most read from the connection into one message, and the most taken in one.
pub const CHUNK: usize = towa_guest_proto::PORT_DATA_MAX;
/// How long a connect may take (on the loopback it is answered at once unless the listener's
/// backlog is full).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn invalid(message: impl Into<String>) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

/// The port of an open, if it is one (1 to 65535).
pub fn number(port: u32) -> Result<u16, Status> {
    u16::try_from(port)
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| invalid(format!("port {port}: not 1 to 65535")))
}

async fn connect_to(addr: SocketAddr) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "no answer within 10 s",
        )),
    }
}

/// A connection to `port` on 127.0.0.1, or on [::1] if nothing listens on 127.0.0.1 (a server
/// bound to `localhost` may have taken the IPv6 one only).
pub async fn connect(port: u16) -> Result<TcpStream, Status> {
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let e = match connect_to(v4).await {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    if e.kind() != std::io::ErrorKind::ConnectionRefused {
        return Err(
            ErrorDetail::new(ErrorKind::Internal, format!("connecting to {v4}: {e}")).into(),
        );
    }
    // Whatever the IPv6 try says (refused, or no IPv6 at all), the answer is v4's refusal.
    if let Ok(s) = connect_to(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
        return Ok(s);
    }
    Err(ErrorDetail::new(
        ErrorKind::ConnectionRefused,
        format!("nothing listens on port {port} in the machine"),
    )
    .into())
}

fn reset(e: std::io::Error) -> Status {
    ErrorDetail::new(
        ErrorKind::ConnectionReset,
        format!("the connection in the machine broke: {e}"),
    )
    .into()
}

fn response(msg: port_response::Msg) -> Result<PortResponse, Status> {
    Ok(PortResponse { msg: Some(msg) })
}

/// Why one direction stopped short: an error to tell the client, or none when the client is
/// gone (there is nobody to tell).
type Stop = Option<Status>;

/// The client's side to the connection, until `close_write`, which shuts the connection's
/// writing side (the reading side goes on). The input ending without it means the client went
/// away.
async fn up(mut input: Streaming<PortRequest>, mut wr: WriteHalf<'_>) -> Result<(), Stop> {
    loop {
        match input.message().await {
            Ok(Some(PortRequest { msg: Some(m) })) => match m {
                port_request::Msg::Data(d) if d.len() > CHUNK => {
                    return Err(Some(invalid(format!(
                        "data of {} bytes: at most {CHUNK} in one message",
                        d.len()
                    ))));
                }
                port_request::Msg::Data(d) => wr.write_all(&d).await.map_err(|e| Some(reset(e)))?,
                port_request::Msg::CloseWrite(_) => {
                    return wr.shutdown().await.map_err(|e| Some(reset(e)));
                }
                port_request::Msg::Open(_) => {
                    return Err(Some(invalid("open after the first message")));
                }
            },
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Err(None),
        }
    }
}

/// The connection to the client, until the connection's EOF, passed on as `eof`.
async fn down(
    mut rd: ReadHalf<'_>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
) -> Result<(), Stop> {
    // Read into a buffer whose filled part leaves as the message, uncopied.
    let mut buf = bytes::BytesMut::new();
    loop {
        buf.reserve(CHUNK);
        let n = (&mut rd)
            .take(CHUNK as u64)
            .read_buf(&mut buf)
            .await
            .map_err(|e| Some(reset(e)))?;
        let msg = if n == 0 {
            port_response::Msg::Eof(PortEof {})
        } else {
            port_response::Msg::Data(buf.split().freeze())
        };
        tx.send(response(msg)).await.map_err(|_| None)?;
        if n == 0 {
            return Ok(());
        }
    }
}

/// Relays `stream` and the client's stream until both directions ended (then the response ends
/// cleanly), one broke (the response ends with its error, and the connection is reset), the
/// client went away, or the agent lets go of its connections (`cut`: shutdown or checkpoint).
pub async fn relay(
    mut stream: TcpStream,
    input: Streaming<PortRequest>,
    tx: mpsc::Sender<Result<PortResponse, Status>>,
    mut cut: watch::Receiver<u64>,
) {
    let _ = stream.set_nodelay(true);
    if tx
        .send(response(port_response::Msg::Opened(PortOpened {})))
        .await
        .is_err()
    {
        reset_connection(stream);
        return;
    }
    // None: both directions ended; Some: the relay stopped short (with an error to tell, or not).
    let stop: Option<Stop> = {
        let (rd, wr) = stream.split();
        let both = async { tokio::try_join!(up(input, wr), down(rd, tx.clone())) };
        tokio::select! {
            r = both => r.err(),
            // Not a guest error: towa-node reports it as the guest going away, as for exec.
            _ = cut.changed() => Some(Some(Status::unavailable("the machine is shutting down or being suspended"))),
            _ = tx.closed() => Some(None),
        }
    };
    let Some(stop) = stop else { return };
    reset_connection(stream);
    if let Some(s) = stop {
        tx.send(Err(s)).await.ok();
    }
}

/// Closes `stream` with a reset (RST), not a FIN.
fn reset_connection(stream: TcpStream) {
    let _ = stream.set_zero_linger();
    drop(stream);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_1_to_65535() {
        assert!(number(0).is_err());
        assert_eq!(number(1).unwrap(), 1);
        assert_eq!(number(65535).unwrap(), 65535);
        assert!(number(65536).is_err());
    }

    #[tokio::test]
    async fn a_port_nobody_listens_on_is_refused() {
        // A port just let go of: nothing listens on it.
        let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let s = connect(port).await.err().unwrap();
        let d = ErrorDetail::from_status(&s).unwrap();
        assert_eq!(d.kind(), ErrorKind::ConnectionRefused, "{s:?}");
        assert!(d.message.contains(&format!("port {port}")));
    }
}
