//! towa-broker over a Unix socket, as a node's kanata reaches it. What it answers is tested
//! with towa-api (crates/towa-api/tests/broker.rs); here, that kanata's interface works.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio_stream::wrappers::UnixListenerStream;
use towa_api::db::Db;
use towa_broker::Service;
use towa_broker::proto::Target;
use towa_broker::proto::broker_client::BrokerClient;

#[tokio::test]
async fn kanata_asks_over_a_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/towa.db?mode=rwc", dir.path().display());
    // towa-broker never makes the schema.
    assert!(Db::connect_existing(&url).await.is_err());
    Db::connect(&url).await.unwrap();
    let db = Db::connect_existing(&url).await.unwrap();
    let broker = towa_api::broker::Broker {
        source: "towa".into(),
        vault: towa_api::vault::Vault::from_keys(&[[1; 32]]).unwrap(),
        machine_token_slot: None,
    };
    let socket = dir.path().join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(Service::new(db, broker, Duration::from_secs(30)).server())
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    let channel = tonic::transport::Endpoint::from_static("http://broker")
        .connect_with_connector(tower::service_fn(move |_| {
            let socket = socket.clone();
            async move {
                Ok::<_, std::io::Error>(TokioIo::new(
                    tokio::net::UnixStream::connect(socket).await?,
                ))
            }
        }))
        .await
        .unwrap();
    let mut client = BrokerClient::new(channel);
    let r = client
        .resolve(Target {
            r#ref: "crd_nope".into(),
            client: "mch_nope".into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(r.value.is_none());
    assert_eq!(
        r.reason,
        towa_api::broker::Refusal::NoSuchCredential.as_str()
    );
    let e = client
        .rewrite(towa_broker::proto::RewriteRequest::default())
        .await
        .unwrap_err();
    assert_eq!(e.code(), tonic::Code::Unimplemented);
}
