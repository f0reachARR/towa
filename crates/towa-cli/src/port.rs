//! `towa port-forward`: local TCP listeners, each connection relayed to a port on the machine's
//! loopback through the node's data plane (ConnectPort), one stream per connection.
//!
//! Each connection has an HTTP/2 connection of its own to the node: on a shared one, a forward
//! whose reader stalls would take the connection's flow-control window from the others.
//!
//! Only an EOF is passed on as a half-close (a FIN); a connection that breaks or is refused is
//! reset, so that its peer does not take a cut transfer for a whole one.
//!
//! Data plane tokens live 60 s and are checked only when a stream opens: one is kept for
//! `TOKEN_REUSE` and fetched again after it, or when the node refuses it.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};
use towa_node_proto::data_token::Op;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, PortCloseWrite, PortOpen, PortRequest, PortResponse, port_request,
    port_response,
};

use crate::client::Client;
use crate::data::Access;

/// The most read from a local connection into one message.
const CHUNK: usize = towa_node_proto::PORT_DATA_MAX;
/// How long a token is used before a new one is fetched (they live 60 s).
const TOKEN_REUSE: Duration = Duration::from_secs(40);

/// One `[ADDR:]LOCAL:REMOTE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub local: SocketAddr,
    pub remote: u16,
}

/// `[ADDR:]LOCAL:REMOTE`: ADDR defaults to 127.0.0.1 (an IPv6 one in brackets), LOCAL 0 picks
/// a free port, REMOTE is 1 to 65535.
pub fn parse_mapping(s: &str) -> Result<Mapping, String> {
    let bad = || format!("{s}: not [ADDR:]LOCAL:REMOTE");
    let (rest, remote) = s.rsplit_once(':').ok_or_else(bad)?;
    let remote: u16 = remote
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("{s}: the machine's port is 1 to 65535"))?;
    let (addr, local) = match rest.rsplit_once(':') {
        Some((a, l)) => (a.trim_start_matches('[').trim_end_matches(']'), l),
        None => ("127.0.0.1", rest),
    };
    let local: u16 = local
        .parse()
        .map_err(|_| format!("{s}: the local port is 0 to 65535"))?;
    let addr = addr
        .parse()
        .map_err(|_| format!("{s}: {addr} is not an IP address"))?;
    Ok(Mapping {
        local: SocketAddr::new(addr, local),
        remote,
    })
}

/// What the connections share: where the node is, and the token.
struct Forward {
    api: Client,
    machine: String,
    endpoint: Endpoint,
    token: Mutex<(String, Instant)>,
}

/// A refusal no later connection would get past.
fn lasting(e: &ErrorDetail) -> Option<String> {
    match e.kind() {
        ErrorKind::Unsupported => Some(format!(
            "{}; the machine's guest agent cannot forward ports (stop and start the machine for a newer one)",
            e.message
        )),
        _ => None,
    }
}

fn describe(s: &tonic::Status, port: u16) -> String {
    match ErrorDetail::from_status(s) {
        Some(d) if d.kind() == ErrorKind::ConnectionRefused => {
            format!("nothing listens on port {port} in the machine")
        }
        Some(d) => format!("port {port}: {:?}: {}", d.kind(), d.message),
        None => format!("port {port}: {}", s.message()),
    }
}

impl Forward {
    /// A token: the one kept while it is fresh, else a new one (`stale` forces it).
    async fn token(&self, stale: bool) -> Result<String, String> {
        {
            let t = self.token.lock().unwrap();
            if !stale && t.1.elapsed() < TOKEN_REUSE {
                return Ok(t.0.clone());
            }
        }
        let (api, machine) = (self.api.clone(), self.machine.clone());
        let a = tokio::task::spawn_blocking(move || api.try_access(&machine, &[Op::Port]))
            .await
            .map_err(|e| e.to_string())??;
        *self.token.lock().unwrap() = (a.token.clone(), Instant::now());
        Ok(a.token)
    }

    async fn open_with(
        &self,
        channel: &Channel,
        token: &str,
        port: u16,
    ) -> Result<(mpsc::Sender<PortRequest>, tonic::Streaming<PortResponse>), tonic::Status> {
        let (tx, rx) = mpsc::channel(4);
        let open = port_request::Msg::Open(PortOpen {
            machine_id: self.machine.clone(),
            port: port.into(),
        });
        tx.send(PortRequest { msg: Some(open) }).await.ok();
        let mut req = tonic::Request::new(ReceiverStream::new(rx));
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|_| tonic::Status::internal("a token that is not ASCII"))?,
        );
        let rx = DataClient::new(channel.clone())
            .connect_port(req)
            .await?
            .into_inner();
        Ok((tx, rx))
    }

    /// A stream to `port` on a connection of its own, answered `opened`; once more with a new
    /// token if the node refuses the kept one.
    async fn open(
        &self,
        port: u16,
    ) -> Result<(mpsc::Sender<PortRequest>, tonic::Streaming<PortResponse>), String> {
        let channel = self
            .endpoint
            .connect()
            .await
            .map_err(|e| format!("port {port}: the node's data plane: {e}"))?;
        let mut stale = false;
        loop {
            let token = self.token(stale).await?;
            let s = match self.open_with(&channel, &token, port).await {
                Ok((tx, mut rx)) => match rx.message().await {
                    Ok(Some(PortResponse {
                        msg: Some(port_response::Msg::Opened(_)),
                    })) => return Ok((tx, rx)),
                    Ok(_) => return Err(format!("port {port}: no answer from the machine")),
                    Err(s) => s,
                },
                Err(s) => s,
            };
            if s.code() == tonic::Code::Unimplemented {
                crate::fail(
                    "the machine's node cannot forward ports (a towa-node older than ConnectPort)",
                );
            }
            if let Some(why) = ErrorDetail::from_status(&s).as_ref().and_then(lasting) {
                crate::fail(why);
            }
            if s.code() == tonic::Code::Unauthenticated && !stale {
                stale = true;
                continue;
            }
            return Err(describe(&s, port));
        }
    }
}

/// The local side to the machine's, until its EOF (then `close_write`). A read error leaves
/// without it: the node drops the machine's connection.
async fn up(mut rd: ReadHalf<'_>, tx: mpsc::Sender<PortRequest>) -> Result<(), String> {
    let mut buf = vec![0; CHUNK];
    loop {
        let n = rd.read(&mut buf).await.map_err(|e| e.to_string())?;
        let msg = if n == 0 {
            port_request::Msg::CloseWrite(PortCloseWrite {})
        } else {
            port_request::Msg::Data(buf[..n].to_vec())
        };
        if tx.send(PortRequest { msg: Some(msg) }).await.is_err() {
            // The stream ended; the other direction says why.
            return Ok(());
        }
        if n == 0 {
            return Ok(());
        }
    }
}

/// The machine's side to the local one: its EOF shuts the local connection's writing side,
/// and the stream's end is the relay's.
async fn down(
    mut rx: tonic::Streaming<PortResponse>,
    mut wr: WriteHalf<'_>,
    port: u16,
) -> Result<(), String> {
    loop {
        match rx.message().await.map_err(|s| describe(&s, port))? {
            Some(PortResponse { msg: Some(m) }) => match m {
                port_response::Msg::Data(d) => wr.write_all(&d).await.map_err(|e| e.to_string())?,
                port_response::Msg::Eof(_) => wr.shutdown().await.map_err(|e| e.to_string())?,
                port_response::Msg::Opened(_) => {}
            },
            Some(_) => {}
            None => return Ok(()),
        }
    }
}

/// One local connection, relayed until both sides are done or one breaks (then, or if the
/// stream does not open, it is reset).
async fn relay(f: Arc<Forward>, mut conn: TcpStream, port: u16) -> Result<(), String> {
    let _ = conn.set_nodelay(true);
    let r = match f.open(port).await {
        Ok((tx, rx)) => {
            let (rd, wr) = conn.split();
            tokio::try_join!(up(rd, tx), down(rx, wr, port)).map(|_| ())
        }
        Err(e) => Err(e),
    };
    if r.is_err() {
        let _ = conn.set_zero_linger();
    }
    r
}

async fn accept(f: Arc<Forward>, listener: TcpListener, port: u16) {
    loop {
        match listener.accept().await {
            Ok((conn, _)) => {
                let f = f.clone();
                tokio::spawn(async move {
                    if let Err(e) = relay(f, conn, port).await {
                        eprintln!("towa: {e}");
                    }
                });
            }
            Err(e) => {
                // Out of descriptors, say: the listener goes on.
                eprintln!("towa: accepting: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Listens on every mapping, prints each (a JSON line on stdout, a sentence on stderr), and
/// forwards until Ctrl-C.
pub async fn forward(api: Client, first: Access, maps: Vec<Mapping>) -> ! {
    let endpoint = Endpoint::from_shared(first.endpoint.clone())
        .unwrap_or_else(|e| crate::fail(format!("{}: {e}", first.endpoint)));
    let f = Arc::new(Forward {
        api,
        machine: first.machine.clone(),
        endpoint,
        token: Mutex::new((first.token, Instant::now())),
    });
    for m in maps {
        let listener = TcpListener::bind(m.local)
            .await
            .unwrap_or_else(|e| crate::fail(format!("{}: {e}", m.local)));
        let local = listener.local_addr().unwrap_or(m.local);
        println!(
            "{}",
            serde_json::json!({"local": local.to_string(), "machine": f.machine, "port": m.remote})
        );
        eprintln!(
            "towa: forwarding {local} to port {} in {}",
            m.remote, f.machine
        );
        tokio::spawn(accept(f.clone(), listener, m.remote));
    }
    let _ = tokio::signal::ctrl_c().await;
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_parse() {
        let m = |s: &str| parse_mapping(s);
        assert_eq!(
            m("8080:80").unwrap(),
            Mapping {
                local: "127.0.0.1:8080".parse().unwrap(),
                remote: 80
            }
        );
        assert_eq!(
            m("0.0.0.0:0:3000").unwrap().local,
            "0.0.0.0:0".parse().unwrap()
        );
        assert_eq!(
            m("[::1]:9000:22").unwrap().local,
            "[::1]:9000".parse().unwrap()
        );
        for bad in [
            "80",
            "8080:0",
            "8080:65536",
            "x:80",
            "nohost:1:2",
            "70000:1",
        ] {
            assert!(m(bad).is_err(), "{bad}");
        }
    }
}
