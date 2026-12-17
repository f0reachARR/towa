//! What one client can make the data plane hold: the size of a message and of the data in it,
//! streams checked before they are read, and connections.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::exec::*;
use common::*;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use towa_node_proto::DATA_CHUNK_MAX;
use towa_node_proto::v1::{
    ExecRequest, WriteFileHeader, WriteFileRequest, exec_request, write_file_request,
};

async fn running_machine(h: &mut Harness, id: &str) {
    h.import("img").await;
    h.put(spec(id, 1, DesiredState::Running)).await.unwrap();
    h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

#[tokio::test]
async fn data_beyond_a_chunk_is_refused() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;

    // Exec stdin: the stream ends with the error.
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    s.started().await;
    s.send(exec_request::Msg::Stdin(vec![b'x'; DATA_CHUNK_MAX].into()))
        .await;
    s.send(exec_request::Msg::Stdin(
        vec![b'x'; DATA_CHUNK_MAX + 1].into(),
    ))
    .await;
    // Bounded: a node that took it would have cat echo without end.
    let e = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match s.next().await {
                Ok(_) => continue,
                Err(e) => break e,
            }
        }
    })
    .await
    .expect("the stream ends with an error");
    assert_eq!(e.kind(), ErrorKind::InvalidArgument, "{e:?}");

    // A file: refused, and nothing is written.
    let path = "/tmp/towa-limits-file";
    let msgs = vec![
        WriteFileRequest {
            msg: Some(write_file_request::Msg::Header(WriteFileHeader {
                machine_id: "m".into(),
                path: path.into(),
                mode: 0o644,
                user: String::new(),
                size: (DATA_CHUNK_MAX + 1) as u64,
            })),
        },
        WriteFileRequest {
            msg: Some(write_file_request::Msg::Data(
                vec![0; DATA_CHUNK_MAX + 1].into(),
            )),
        },
    ];
    let mut req = tonic::Request::new(tokio_stream::iter(msgs));
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", h.data.token("m")).parse().unwrap(),
    );
    let e = status_error(h.data.client.write_file(req).await.unwrap_err());
    assert_eq!(e.kind(), ErrorKind::InvalidArgument, "{e:?}");
    assert!(stat_file(&mut h.data, "m", path).await.is_err());
}

#[tokio::test]
async fn a_message_beyond_the_bound_is_refused() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;
    let big = "x".repeat(serve::MESSAGE_MAX);
    let first = ExecRequest {
        msg: Some(start("m", &["echo", &big])),
    };
    let mut req = tonic::Request::new(tokio_stream::iter(vec![first]));
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", h.data.token("m")).parse().unwrap(),
    );
    // tonic's own refusal, before the node reads it.
    let e = h.data.client.exec(req).await.unwrap_err();
    assert_eq!(e.code(), tonic::Code::OutOfRange, "{e:?}");
    // One under it is taken: an argv of a few hundred KiB (Linux takes at most 128 KiB in one
    // argument).
    let arg = "y".repeat(100 * 1024);
    let mut s = open(&mut h.data, start("m", &["true", &arg, &arg, &arg]))
        .await
        .unwrap();
    s.started().await;
    s.read_to_exit().await;
}

/// A stream with a token for `machine` that never sends its first message.
async fn silent_exec(
    data: &Data,
    token: Option<&str>,
) -> (
    mpsc::Sender<ExecRequest>,
    tokio::task::JoinHandle<Result<(), ErrorDetail>>,
) {
    let (tx, rx) = mpsc::channel(1);
    let mut req = tonic::Request::new(ReceiverStream::new(rx));
    if let Some(t) = token {
        req.metadata_mut()
            .insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    let mut client = data.client.clone();
    let call =
        tokio::spawn(async move { client.exec(req).await.map(|_| ()).map_err(status_error) });
    (tx, call)
}

#[tokio::test]
async fn streams_are_checked_and_counted_before_their_first_message() {
    let mut h = Harness::new().await;
    running_machine(&mut h, "m").await;

    // Without a token, or with a bad one: refused at once, without waiting for a message.
    for t in [None, Some("towa_dp_nonsense.x")] {
        let (_tx, call) = silent_exec(&h.data, t).await;
        let r = tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .expect("refused before the first message")
            .unwrap();
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Unauthenticated);
    }

    // With a token, counted against its machine while silent.
    let token = h.data.token("m");
    let mut held = vec![];
    for _ in 0..towa_node::data::MAX_STREAMS {
        held.push(silent_exec(&h.data, Some(&token)).await);
    }
    // Let them reach the node.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_tx, call) = silent_exec(&h.data, Some(&token)).await;
    let r = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .expect("refused at once")
        .unwrap();
    assert_eq!(r.unwrap_err().kind(), ErrorKind::NoCapacity);
    // A call of one message counts against the machine too, before its message is read: only
    // that machine's calls wait for room.
    let e = stat_file(&mut h.data, "m", "/").await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NoCapacity, "{e:?}");
    running_machine(&mut h, "m2").await;
    stat_file(&mut h.data, "m2", "/").await.unwrap();
    // The first message must name the token's machine.
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let other = token_for(&h.data, "other");
    let e = open_with(&mut h.data, Some(&other), start("m", &["true"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::Unauthenticated);
}

fn token_for(data: &Data, machine: &str) -> String {
    data.token(machine)
}

#[tokio::test]
async fn connections_beyond_the_bound_wait() {
    let h = Harness::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = NodeService::new(h.node.clone()).into_server();
    let admission = DataService::new(h.node.clone(), vec![public_key()]).admission();
    tokio::spawn(async move {
        serve::builder(admission)
            .add_service(svc)
            .serve_with_incoming(serve::incoming(listener, 1))
            .await
            .unwrap();
    });
    let connect = || async {
        let ch = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_lazy();
        NodeClient::new(ch)
    };
    let mut first = connect().await;
    first.get_state(GetStateRequest {}).await.unwrap();
    let mut second = connect().await;
    let waiting = tokio::spawn(async move { second.get_state(GetStateRequest {}).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "a second connection was served");
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("served once the first went")
        .unwrap()
        .unwrap();
}
