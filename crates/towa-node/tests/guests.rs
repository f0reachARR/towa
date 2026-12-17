//! The guest agents the data plane keeps for running machines: one connection for short calls
//! and what the agent can do, let go of when the machine stops; streams on connections of
//! their own.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::exec::*;
use common::port::connect;
use common::*;
use tokio::io::AsyncWriteExt;

async fn running_machine(h: &mut Harness, id: &str, generation: u64) {
    h.put(spec(id, generation, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, generation, Phase::Running))
        .await;
}

#[tokio::test]
async fn short_calls_share_one_connection_while_the_machine_runs() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    for _ in 0..5 {
        stat_file(&mut h.data, "m", "/").await.unwrap();
        list_execs(&mut h.data, "m").await.unwrap();
    }
    assert_eq!(h.runtime.guest_connections("m"), 1);
}

/// What the agent can do is asked again after a stop and a start: an older agent then is
/// refused what it cannot do.
#[tokio::test]
async fn capabilities_are_asked_again_after_a_restart_of_the_machine() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    stat_file(&mut h.data, "m", "/").await.unwrap();

    h.runtime
        .set_guest_lacking("m", towa_guest_proto::capability::FILES);
    // Still the agent asked before: it can.
    stat_file(&mut h.data, "m", "/").await.unwrap();
    h.put(spec("m", 2, DesiredState::Stopped)).await.unwrap();
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    running_machine(&mut h, "m", 3).await;
    let e = stat_file(&mut h.data, "m", "/").await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
}

/// A machine that died behind the node's back: the kept connection goes with it, and the
/// machine started again is reached anew.
#[tokio::test]
async fn a_machine_that_died_is_reached_anew() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    stat_file(&mut h.data, "m", "/").await.unwrap();
    h.runtime.crash("m");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match stat_file(&mut h.data, "m", "/").await {
            Ok(_) if h.runtime.observed("m") == Observed::Running => break,
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never reached again"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Forwarded ports whose clients stop reading hold up nothing else of the machine: each
/// stream has a connection of its own to the guest.
#[tokio::test]
async fn stalled_streams_do_not_hold_up_a_new_exec() {
    let mut h = Harness::new().await;
    h.import("img").await;
    running_machine(&mut h, "m", 1).await;
    // A server (the fake machine shares the host's network) that writes without end.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let chunk = vec![b'x'; 64 * 1024];
                while c.write_all(&chunk).await.is_ok() {}
            });
        }
    });
    // Each on a client connection of its own, as the CLI forwards ports: the windows towards
    // the client are the client's.
    let data = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = data.local_addr().unwrap();
    let svc = DataService::new(h.node.clone(), vec![public_key()]);
    tokio::spawn(
        serve::builder(svc.admission())
            .add_service(svc.into_server())
            .serve_with_incoming(serve::incoming(data, serve::MAX_CONNECTIONS)),
    );
    let mut stalled = vec![];
    for _ in 0..8 {
        let ch = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut own = Data {
            client: DataClient::new(ch),
            node_id: h.data.node_id.clone(),
        };
        stalled.push(connect(&mut own, "m", u32::from(port)).await.unwrap());
    }
    // Let the windows fill.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut s = tokio::time::timeout(
        Duration::from_secs(5),
        open(&mut h.data, start("m", &["echo", "through"])),
    )
    .await
    .expect("an exec beside stalled streams")
    .unwrap();
    s.started().await;
    let r = tokio::time::timeout(Duration::from_secs(5), s.read_to_exit())
        .await
        .expect("its output");
    assert_eq!(r.stdout_text(), "through\n");
    drop(stalled);
}
