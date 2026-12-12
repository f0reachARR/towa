//! Contract tests of port forwarding on the data plane (ConnectPort), on the fake runtime,
//! whose guest is the real towa-guest-agent service with its "machine" on the host: the
//! machine's loopback is the host's.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::exec::*;
use common::port::{self as cases, connect, connect_with};
use common::*;
use towa_node_proto::data_token::Op;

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
