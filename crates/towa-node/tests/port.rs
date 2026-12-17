//! Contract tests of port forwarding on the data plane (ConnectPort), on the fake runtime,
//! whose guest is the real towa-guest-agent service with its "machine" on the host: the
//! machine's loopback is the host's.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::exec::*;
use common::port::{self as cases, connect, connect_with};
use common::*;
use tokio::io::AsyncReadExt;
use towa_node_proto::data_token::Op;
use towa_node_proto::v1::{PortRequest, port_request};

/// Reads `sock` until it ends: whether it ended with a reset (true) or an EOF (false).
async fn ends_with_reset(mut sock: tokio::net::TcpStream) -> bool {
    let mut buf = vec![0; 64 * 1024];
    loop {
        match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
            .await
            .expect("the connection ends")
        {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}");
                return true;
            }
        }
    }
}

/// A listener on the machine's loopback (the host's, for the fake) and its port.
async fn listener() -> (tokio::net::TcpListener, u32) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port().into();
    (l, port)
}

async fn running_machine(h: &mut Harness, id: &str) {
    h.import("img").await;
    h.put(spec(id, 1, DesiredState::Running)).await.unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn data_goes_both_ways_and_the_client_closes_first() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::data_goes_both_ways_and_the_client_closes_first(&mut h.data, "m").await;
}

#[tokio::test]
async fn the_machine_closing_first_leaves_the_client_writing() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::the_machine_closing_first_leaves_the_client_writing(&mut h.data, "m").await;
}

#[tokio::test]
async fn a_port_nobody_listens_on_is_refused() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::a_port_nobody_listens_on_is_refused(&mut h.data, "m").await;
}

#[tokio::test]
async fn a_large_transfer_comes_back_whole() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::a_large_transfer_comes_back_whole(&mut h.data, "m").await;
}

#[tokio::test]
async fn a_client_that_leaves_drops_the_connection() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    cases::a_client_that_leaves_drops_the_connection(&mut h.data, "m").await;
}

/// An agent from before ConnectPort is refused at once, not asked.
#[tokio::test]
async fn an_agent_without_port_connect_is_unsupported() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    h.runtime
        .set_guest_lacking("m", towa_guest_proto::capability::PORT_CONNECT);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let e = tokio::time::timeout(
        Duration::from_secs(5),
        connect(&mut h.data, "m", port.into()),
    )
    .await
    .expect("refused at once")
    .err()
    .unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
    // Nothing reached the port.
    let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(accepted.is_err(), "the agent connected");
}

/// A port connection needs a token with port, for this machine; a port token opens nothing
/// else.
#[tokio::test]
async fn ports_take_only_port_tokens_for_the_machine() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    running_machine(&mut h, "other").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port: u32 = listener.local_addr().unwrap().port().into();
    let node = h.data.node_id.clone();
    for (what, t) in [
        (
            "exec and files",
            Some(token(&node, "m", &[Op::Exec, Op::Files])),
        ),
        (
            "another machine's",
            Some(token(&node, "other", &[Op::Port])),
        ),
        ("none", None),
    ] {
        let e = connect_with(&mut h.data, t.as_deref(), "m", port)
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Unauthenticated, "{what}");
    }
    let port_only = token(&node, "m", &[Op::Port]);
    let e = open_with(&mut h.data, Some(&port_only), start("m", &["true"]))
        .await
        .err()
        .unwrap();
    assert_eq!(
        e.kind(),
        ErrorKind::Unauthenticated,
        "exec with a port token"
    );
    let mut req = tonic::Request::new(towa_node_proto::v1::StatFileRequest {
        machine_id: "m".into(),
        path: "/".into(),
    });
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {port_only}").parse().unwrap(),
    );
    let e = status_error(h.data.client.stat_file(req).await.err().unwrap());
    assert_eq!(
        e.kind(),
        ErrorKind::Unauthenticated,
        "files with a port token"
    );
    // The port token gets in.
    connect_with(&mut h.data, Some(&port_only), "m", port)
        .await
        .unwrap();
    listener.accept().await.unwrap();
}

/// A machine has at most MAX_PORT_STREAMS forwarded connections at once, counted apart from
/// its other streams.
#[tokio::test]
async fn a_machine_has_a_bounded_number_of_port_connections() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port: u32 = listener.local_addr().unwrap().port().into();
    let accepted = tokio::spawn(async move {
        let mut kept = vec![];
        while let Ok((s, _)) = listener.accept().await {
            kept.push(s);
        }
    });
    let mut open_ones = vec![];
    for _ in 0..towa_node::data::MAX_PORT_STREAMS {
        open_ones.push(connect(&mut h.data, "m", port).await.unwrap());
    }
    let e = connect(&mut h.data, "m", port).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::NoCapacity);
    // Exec still opens.
    let mut s = open(&mut h.data, start("m", &["true"])).await.unwrap();
    s.started().await;
    s.read_to_exit().await;
    // One closes: room for one more.
    open_ones.pop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    connect(&mut h.data, "m", port).await.unwrap();
    accepted.abort();
}

/// A machine that stops ends its forwarded connections.
#[tokio::test]
async fn stopping_the_machine_ends_its_port_connections() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port: u32 = listener.local_addr().unwrap().port().into();
    let mut c = connect(&mut h.data, "m", port).await.unwrap();
    let (_kept, _) = listener.accept().await.unwrap();
    h.put(spec("m", 2, DesiredState::Stopped)).await.unwrap();
    let e = c.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::GuestUnreachable, "{e:?}");
}

/// Only close_write reaches the server in the machine as an EOF; a client that leaves without
/// it, and a machine that stops, reach it as a reset, so a cut upload is not taken for a whole
/// one.
#[tokio::test]
async fn an_abnormal_end_reaches_the_machine_as_a_reset() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let (l, port) = listener().await;
    // A clean end, for comparison: an EOF.
    let mut c = connect(&mut h.data, "m", port).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    c.send(b"whole").await;
    c.close_write().await;
    assert!(
        !ends_with_reset(sock).await,
        "close_write reached the server as a reset"
    );
    // The client leaves without close_write.
    let mut c = connect(&mut h.data, "m", port).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    c.send(b"cut sho").await;
    drop(c);
    assert!(ends_with_reset(sock).await);
    // The machine stops.
    let _c = connect(&mut h.data, "m", port).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    h.put(spec("m", 2, DesiredState::Stopped)).await.unwrap();
    assert!(ends_with_reset(sock).await);
}

/// Data over 64 KiB in one message is refused as the proto says, by the node and by the guest
/// agent (asked directly), and the connection in the machine is reset.
#[tokio::test]
async fn data_over_64_kib_in_one_message_is_refused() {
    use towa_node::runtime::Runtime;
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let (l, port) = listener().await;
    let mut c = connect(&mut h.data, "m", port).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    let big = port_request::Msg::Data(vec![1; towa_node_proto::PORT_DATA_MAX + 1].into());
    let tx = c.tx.as_ref().unwrap();
    tx.send(PortRequest { msg: Some(big) }).await.unwrap();
    let e = c.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidArgument, "{e:?}");
    assert!(ends_with_reset(sock).await);
    // Exactly 64 KiB goes.
    let mut c = connect(&mut h.data, "m", port).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    c.send(&vec![2; towa_node_proto::PORT_DATA_MAX]).await;
    c.close_write().await;
    assert!(!ends_with_reset(sock).await);

    // The guest agent, past the node.
    use towa_guest_proto::v1 as guest;
    let channel = h.runtime.guest("m").await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    for m in [
        guest::port_request::Msg::Open(guest::PortOpen { port }),
        guest::port_request::Msg::Data(vec![3; towa_guest_proto::PORT_DATA_MAX + 1].into()),
    ] {
        tx.send(guest::PortRequest { msg: Some(m) }).await.unwrap();
    }
    let mut out = guest::guest_client::GuestClient::new(channel)
        .connect_port(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    let (sock, _) = l.accept().await.unwrap();
    let s = loop {
        match out.message().await {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("the guest took data over 64 KiB"),
            Err(s) => break s,
        }
    };
    let d = guest::ErrorDetail::from_status(&s).unwrap();
    assert_eq!(d.kind(), guest::ErrorKind::InvalidArgument, "{s:?}");
    assert!(ends_with_reset(sock).await);
    drop(tx);
}
