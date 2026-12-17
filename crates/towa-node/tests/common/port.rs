//! Port forwarding over the data plane (ConnectPort), for tests on any runtime: the client,
//! and the cases that hold on every runtime class. The servers in the machine are perl
//! (perl-base, in every Debian and Ubuntu image) started with exec.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;
use towa_node_proto::data_token::Op;
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, PortCloseWrite, PortOpen, PortRequest, PortResponse, port_request,
    port_response,
};

use super::exec::*;

/// The most data a client puts in one message.
pub const CHUNK: usize = 64 * 1024;

/// One forwarded connection.
pub struct Conn {
    pub tx: Option<mpsc::Sender<PortRequest>>,
    pub rx: Streaming<PortResponse>,
}

pub fn port_token(data: &Data, machine: &str) -> String {
    token(&data.node_id, machine, &[Op::Port])
}

pub async fn connect_with(
    data: &mut Data,
    token: Option<&str>,
    machine: &str,
    port: u32,
) -> Result<Conn, ErrorDetail> {
    let (tx, rx) = mpsc::channel(4);
    let open = port_request::Msg::Open(PortOpen {
        machine_id: machine.into(),
        port,
    });
    tx.send(PortRequest { msg: Some(open) }).await.unwrap();
    let mut req = tonic::Request::new(ReceiverStream::new(rx));
    if let Some(t) = token {
        req.metadata_mut()
            .insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    let rx = data
        .client
        .connect_port(req)
        .await
        .map_err(status_error)?
        .into_inner();
    Ok(Conn { tx: Some(tx), rx })
}

/// A connection to `port` in the machine with a port token; answered `opened`.
pub async fn connect(data: &mut Data, machine: &str, port: u32) -> Result<Conn, ErrorDetail> {
    let t = port_token(data, machine);
    let mut c = connect_with(data, Some(&t), machine, port).await?;
    match c.next().await? {
        Some(port_response::Msg::Opened(_)) => Ok(c),
        other => panic!("expected opened, got {other:?}"),
    }
}

impl Conn {
    pub async fn send(&mut self, data: &[u8]) {
        let tx = self.tx.as_ref().expect("still writing");
        for c in data.chunks(CHUNK) {
            let m = port_request::Msg::Data(c.to_vec().into());
            tx.send(PortRequest { msg: Some(m) }).await.unwrap();
        }
    }

    /// Done writing: the connection in the machine is shut for writing.
    pub async fn close_write(&mut self) {
        let tx = self.tx.take().expect("still writing");
        let m = port_request::Msg::CloseWrite(PortCloseWrite {});
        tx.send(PortRequest { msg: Some(m) }).await.unwrap();
    }

    pub async fn next(&mut self) -> Result<Option<port_response::Msg>, ErrorDetail> {
        match tokio::time::timeout(Duration::from_secs(30), self.rx.message()).await {
            Err(_) => panic!("timed out waiting on a forwarded port"),
            Ok(Ok(m)) => Ok(m.and_then(|m| m.msg)),
            Ok(Err(s)) => Err(status_error(s)),
        }
    }

    /// What the machine's side writes until its EOF.
    pub async fn read_to_eof(&mut self) -> Vec<u8> {
        let mut out = vec![];
        loop {
            match self.next().await.unwrap() {
                Some(port_response::Msg::Data(d)) => {
                    assert!(d.len() <= CHUNK, "a chunk of {} bytes", d.len());
                    out.extend(d);
                }
                Some(port_response::Msg::Eof(_)) => return out,
                other => panic!("expected data or eof, got {other:?}"),
            }
        }
    }

    /// The stream ends cleanly (both directions are done).
    pub async fn ends(&mut self) {
        let m = self.next().await.unwrap();
        assert!(m.is_none(), "expected the end, got {m:?}");
    }
}

/// Echoes, once its client is done writing, what it read (then closes).
const ECHO_AFTER_EOF: &str = r#"use IO::Socket::INET; $| = 1;
my $l = IO::Socket::INET->new(LocalAddr => "127.0.0.1", LocalPort => 0, Listen => 8, ReuseAddr => 1) or die "$!";
print "port ", $l->sockport, "\n";
my $c = $l->accept or die "$!"; binmode $c; local $/; my $d = <$c>; $d = "" unless defined $d;
print $c $d; close $c; print "echoed ", length($d), "\n";"#;

/// Speaks first and shuts its writing side, then counts what its client writes until done.
const SPEAKS_FIRST: &str = r#"use IO::Socket::INET; use Socket; $| = 1;
my $l = IO::Socket::INET->new(LocalAddr => "127.0.0.1", LocalPort => 0, Listen => 8, ReuseAddr => 1) or die "$!";
print "port ", $l->sockport, "\n";
my $c = $l->accept or die "$!"; binmode $c; print $c "hello\n"; shutdown($c, SHUT_WR);
local $/; my $d = <$c>; $d = "" unless defined $d; print "read ", length($d), "\n";"#;

/// Takes a port and lets it go: nothing listens on it after.
const FREE_PORT: &str = r#"use IO::Socket::INET; $| = 1;
my $l = IO::Socket::INET->new(LocalAddr => "127.0.0.1", LocalPort => 0, Listen => 1) or die "$!";
print "port ", $l->sockport, "\n";"#;

/// Starts the perl `script` in the machine; the port it said it listens on, and its exec.
pub async fn server(data: &mut Data, m: &str, script: &str) -> (u32, Session) {
    let mut s = open(data, start(m, &["perl", "-e", script])).await.unwrap();
    s.started().await;
    let r = s.read_until(|r| r.stdout_text().ends_with('\n')).await;
    let port = r
        .stdout_text()
        .trim()
        .strip_prefix("port ")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("the server said {r:?}"));
    (port, s)
}

/// Every case, one after the other, on one machine.
pub async fn all(data: &mut Data, m: &str) {
    eprintln!("port case: data_goes_both_ways_and_the_client_closes_first");
    data_goes_both_ways_and_the_client_closes_first(data, m).await;
    eprintln!("port case: the_machine_closing_first_leaves_the_client_writing");
    the_machine_closing_first_leaves_the_client_writing(data, m).await;
    eprintln!("port case: a_port_nobody_listens_on_is_refused");
    a_port_nobody_listens_on_is_refused(data, m).await;
    eprintln!("port case: a_large_transfer_comes_back_whole");
    a_large_transfer_comes_back_whole(data, m).await;
    eprintln!("port case: a_client_that_leaves_drops_the_connection");
    a_client_that_leaves_drops_the_connection(data, m).await;
}

/// The client writes, closes its writing side, and still reads what the server writes after.
pub async fn data_goes_both_ways_and_the_client_closes_first(data: &mut Data, m: &str) {
    let (port, mut srv) = server(data, m, ECHO_AFTER_EOF).await;
    let mut c = connect(data, m, port).await.unwrap();
    c.send(b"hello ").await;
    c.send(b"world").await;
    c.close_write().await;
    assert_eq!(c.read_to_eof().await, b"hello world");
    c.ends().await;
    let r = srv.read_to_exit().await;
    assert!(r.stdout_text().ends_with("echoed 11\n"), "{r:?}");
}

/// The server writes, shuts its writing side, and still reads what the client writes after.
pub async fn the_machine_closing_first_leaves_the_client_writing(data: &mut Data, m: &str) {
    let (port, mut srv) = server(data, m, SPEAKS_FIRST).await;
    let mut c = connect(data, m, port).await.unwrap();
    assert_eq!(c.read_to_eof().await, b"hello\n");
    c.send(&vec![7; 100 * 1024]).await;
    c.close_write().await;
    c.ends().await;
    let r = srv.read_to_exit().await;
    assert!(r.stdout_text().ends_with("read 102400\n"), "{r:?}");
}

/// A port nothing listens on is the call's error; ports out of range too.
pub async fn a_port_nobody_listens_on_is_refused(data: &mut Data, m: &str) {
    let (port, mut srv) = server(data, m, FREE_PORT).await;
    srv.read_to_exit().await;
    let e = connect(data, m, port).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e:?}");
    assert!(e.message.contains(&format!("port {port}")), "{e:?}");
    for bad in [0, 65536] {
        let e = connect(data, m, bad).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::InvalidArgument, "port {bad}: {e:?}");
    }
}

/// Several MiB there and back, unchanged.
pub async fn a_large_transfer_comes_back_whole(data: &mut Data, m: &str) {
    let mut x: u32 = 2463534242;
    let blob: Vec<u8> = (0..5 * 1024 * 1024 + 7)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    let (port, mut srv) = server(data, m, ECHO_AFTER_EOF).await;
    let mut c = connect(data, m, port).await.unwrap();
    c.send(&blob).await;
    c.close_write().await;
    let back = c.read_to_eof().await;
    assert!(back == blob, "{} bytes came back changed", back.len());
    c.ends().await;
    srv.read_to_exit().await;
}

/// A client whose stream ends without close_write is gone: the machine's side sees its
/// connection end (the server does not wait for ever).
pub async fn a_client_that_leaves_drops_the_connection(data: &mut Data, m: &str) {
    let (port, mut srv) = server(data, m, ECHO_AFTER_EOF).await;
    let mut c = connect(data, m, port).await.unwrap();
    c.send(b"abc").await;
    drop(c);
    // It reads to its EOF, then writes to a connection that may be gone (SIGPIPE): it ends,
    // one way or the other.
    srv.read_to_exit().await;
}
