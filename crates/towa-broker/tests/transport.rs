//! towa-broker over a Unix socket and over TCP with TLS, as a node's kanata reaches it. What it answers is tested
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

/// A login's value goes to kanata with its expiry, and kanata keeps it no longer than that.
#[tokio::test]
async fn a_logins_value_carries_its_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/towa.db?mode=rwc", dir.path().display());
    let db = Db::connect(&url).await.unwrap();
    let vault = towa_api::vault::Vault::from_keys(&[[1; 32]]).unwrap();
    let now = towa_api::db::now_ms();
    let expires = now + 20_000;
    let sealed = vault.seal("crd_1", br#"{"value": "gho_x"}"#);
    for (q, binds) in [
        (
            "INSERT INTO principals (id, name, kind, operator, disabled, created_ms) VALUES ('prn_a', 'alice', 'human', 0, 0, 0)",
            vec![],
        ),
        (
            "INSERT INTO members (project, principal, role) VALUES ('prj_p', 'prn_a', 'member')",
            vec![],
        ),
        (
            "INSERT INTO egress_resources (kind, name, body, created_ms, updated_ms) VALUES ('rulesets', 'web', $1, 0, 0)",
            vec![
                r#"{"slots": {"token": {"placeholder": "p_{id}"}}, "inject": [{"slot": "token", "hosts": ["x.test"], "header": "authorization"}]}"#.to_owned(),
            ],
        ),
        (
            "INSERT INTO credentials (id, owner, project, description, source, ref, slot, revoked, created_ms) \
             VALUES ('crd_1', 'prn_a', NULL, '', 'towa', 'crd_1', 'web.token', 0, 0)",
            vec![],
        ),
        (
            "INSERT INTO credential_values (credential, sealed, created_ms) VALUES ('crd_1', $1, 0)",
            vec![sealed],
        ),
        (
            "INSERT INTO machines (id, project, name, template, image, runtime_class, vcpus, memory_bytes, disk_bytes, \
             node, desired, generation, egress_principal, phase, observed_generation, rejected_generation, forgotten, \
             created_ms, updated_ms, network, egress) VALUES ('mch_1', 'prj_p', NULL, 't', 'i', 'fake', 1, 1, 1, 'nod_1', \
             'running', 1, 'prn_a', 'running', 1, 0, 0, 0, 0, 'egress', $1)",
            vec![r#"{"profile": "p", "rulesets": ["web"], "credentials": {"web.token": "crd_1"}}"#.to_owned()],
        ),
    ] {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
        for b in binds {
            query = query.bind(b);
        }
        query.execute(&db.pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO credential_logins (credential, app, refresh_token, access_expires_ms, refresh_ms, state, attempts, \
         lease_until_ms, updated_ms) VALUES ('crd_1', 'github', NULL, $1, NULL, 'active', 0, 0, 0)",
    )
    .bind(expires)
    .execute(&db.pool)
    .await
    .unwrap();
    let broker = towa_api::broker::Broker {
        source: "towa".into(),
        vault,
        machine_token_slot: None,
    };
    let socket = dir.path().join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(Service::new(db.clone(), broker, Duration::from_secs(60)).server())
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
    let ask = || Target {
        r#ref: "crd_1".into(),
        client: "mch_1".into(),
        ..Default::default()
    };
    let r = client.resolve(ask()).await.unwrap().into_inner();
    assert_eq!(r.reason, "");
    let v = r.value.unwrap();
    assert_eq!(v.fields["value"], b"gho_x");
    let at = v.expires_at.unwrap();
    assert_eq!(at.seconds * 1000 + i64::from(at.nanos) / 1_000_000, expires);
    // Not the configured 60 seconds: no longer than the token lives.
    let ttl = r.ttl.unwrap().seconds;
    assert!((18..=20).contains(&ttl), "ttl {ttl}");
    // Past its expiry: no value, and why.
    sqlx::query("UPDATE credential_logins SET access_expires_ms = $1")
        .bind(now - 1)
        .execute(&db.pool)
        .await
        .unwrap();
    let r = client.resolve(ask()).await.unwrap().into_inner();
    assert!(r.value.is_none());
    assert_eq!(r.reason, towa_api::broker::Refusal::LoginExpired.as_str());
    // A value without a login: no expiry, the configured time.
    let n = sqlx::query("DELETE FROM credential_logins")
        .execute(&db.pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(n, 1);
    let r = client.resolve(ask()).await.unwrap().into_inner();
    assert!(r.value.unwrap().expires_at.is_none());
    assert_eq!(r.ttl.unwrap().seconds, 60);
}

/// A CA, and certificates it signs for `names`: (certificate, key) in PEM.
struct Pki {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    ca_pem: String,
}

impl Pki {
    fn new() -> Pki {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let key = rcgen::KeyPair::generate().unwrap();
        let ca_pem = params.self_signed(&key).unwrap().pem();
        Pki {
            issuer: rcgen::Issuer::new(params, key),
            ca_pem,
        }
    }

    fn issue(&self, names: &[&str], purpose: rcgen::ExtendedKeyUsagePurpose) -> (String, String) {
        let mut params =
            rcgen::CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .unwrap();
        params.extended_key_usages = vec![purpose];
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

fn write(dir: &std::path::Path, file: &str, text: &str, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(file);
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

/// Ends the child when the test does, passed or not.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The towa-broker binary itself on `tcp:` with client certificates: it starts (its rustls
/// provider chosen before tonic builds the TLS configuration) and answers kanata.
#[tokio::test]
async fn kanata_asks_over_tcp_with_its_certificate() {
    use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
    use tonic::transport::{Certificate, ClientTlsConfig, Identity};

    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}/towa.db?mode=rwc", dir.path().display());
    Db::connect(&url).await.unwrap();
    let pki = Pki::new();
    let (cert, key) = pki.issue(&["localhost"], ServerAuth);
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    let config = format!(
        r#"listen = "tcp:{addr}"
database_url = "{url}"

[broker]
source = "towa"
key_files = ["{keys}"]

[tls]
cert = "{cert}"
key = "{key}"
client_ca = "{ca}"
"#,
        keys = write(
            dir.path(),
            "credential.key",
            &towa_api::vault::new_key(),
            0o600
        )
        .display(),
        cert = write(dir.path(), "server.pem", &cert, 0o644).display(),
        key = write(dir.path(), "server.key", &key, 0o600).display(),
        ca = write(dir.path(), "ca.pem", &pki.ca_pem, 0o644).display(),
    );
    let config = write(dir.path(), "broker.toml", &config, 0o600);
    let mut child = Child(
        std::process::Command::new(env!("CARGO_BIN_EXE_towa-broker"))
            .arg(&config)
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while tokio::net::TcpStream::connect(addr).await.is_err() {
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("towa-broker ended: {st}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "towa-broker does not listen"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // This process's TLS client needs a provider of its own.
    towa_api::tls::install_provider();
    let (cert, key) = pki.issue(&["kanata.node"], ClientAuth);
    let channel = tonic::transport::Endpoint::from_shared(format!("https://{addr}"))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&pki.ca_pem))
                .domain_name("localhost")
                .identity(Identity::from_pem(cert, key)),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let r = BrokerClient::new(channel)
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
    assert!(child.0.try_wait().unwrap().is_none(), "towa-broker runs on");
}
