//! towa-api and a towa-node (the real one, on the fake runtime) in one
//! process, each restartable without losing what it keeps on disk.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use towa_api::api::{AppState, router};
use towa_api::control;
use towa_api::db::Db;
use towa_node::node::{Config as NodeConfig, Node};

use towa_node::runtime::fake::{FakeImages, FakeRuntime};
use towa_node::server::NodeService;
use towa_node::store::Store;

pub const CLASS: &str = "fake";

/// towa-api's data plane key in the tests; towa-node has its public half.
pub fn signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[9; 32])
}
pub const MIB: i64 = 1024 * 1024;

/// The egress secret source that points at towa-broker in these tests.
pub const BROKER_SOURCE: &str = "towa";

/// The slot that carries a machine's token to towa in these tests.
pub const MACHINE_TOKEN_SLOT: &str = "towa.token";

/// Webhooks in these tests: to the receivers on loopback, tried again soon, given up on soon.
pub fn test_webhooks() -> towa_api::webhooks::Settings {
    towa_api::webhooks::Settings {
        allow_private: true,
        disable_after_secs: 4,
        timeout_secs: 2,
        max_backoff_secs: 1,
    }
}

/// Logins in these tests: to a fake GitHub on loopback (http), refreshed seconds before expiry,
/// a `slow_down` adding a second.
pub fn test_logins() -> towa_api::logins::Settings {
    towa_api::logins::Settings {
        allow_http: true,
        refresh_before_secs: 3,
        slow_down_secs: 1,
        timeout_secs: 2,
        max_backoff_secs: 1,
    }
}

/// The broker towa-api seals values for in these tests; `resolve` opens them with the same.
pub fn test_broker() -> towa_api::broker::Broker {
    towa_api::broker::Broker {
        source: BROKER_SOURCE.into(),
        vault: towa_api::vault::Vault::from_keys(&[[7; towa_api::vault::KEY_LEN]]).unwrap(),
        machine_token_slot: Some(MACHINE_TOKEN_SLOT.into()),
    }
}

pub struct TestNode {
    pub dir: tempfile::TempDir,
    pub runtime: Arc<FakeRuntime>,
    pub images: Arc<FakeImages>,
    pub addr: SocketAddr,
    /// The most machines it takes.
    pub machines: u32,
    pub vcpus: u32,
    /// How long finished operations stay in its `GetState` (set before `up`).
    pub operation_retention: Duration,
    /// kanata in memory, when the node has egress.
    pub kanata: Option<Arc<towa_node::egress::fake::FakeKanata>>,
    /// While set, the node answers every PutEgress with RESOURCE_EXHAUSTED (as one over its
    /// message limit), without looking at it.
    pub refuse_egress: Arc<std::sync::atomic::AtomicBool>,
    /// How many PutEgress were refused so.
    pub refused_egress: Arc<std::sync::atomic::AtomicUsize>,
    /// How long each refusal takes to come, in milliseconds (a node that times out).
    pub refuse_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    rt: Option<tokio::runtime::Runtime>,
}

impl TestNode {
    pub async fn start() -> TestNode {
        Self::start_with(None).await
    }

    /// A node with egress through kanata in memory.
    pub async fn with_egress() -> TestNode {
        Self::start_with(Some(Arc::new(towa_node::egress::fake::FakeKanata::new()))).await
    }

    async fn start_with(kanata: Option<Arc<towa_node::egress::fake::FakeKanata>>) -> TestNode {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let mut n = TestNode {
            dir: tempfile::tempdir().unwrap(),
            runtime: Arc::new(FakeRuntime::new(CLASS)),
            images: Arc::new(FakeImages::new()),
            addr,
            machines: 64,
            vcpus: 64,
            operation_retention: Duration::from_secs(3600),
            kanata,
            refuse_egress: Default::default(),
            refused_egress: Default::default(),
            refuse_delay_ms: Default::default(),
            rt: None,
        };
        n.up().await;
        n
    }

    /// Starts towa-node again on the same address, store and machines, on
    /// a runtime of its own: `down` drops it whole, connections included, as
    /// a process that dies.
    pub async fn up(&mut self) {
        let cfg = NodeConfig {
            resync: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            data_endpoint: format!("http://{}", self.addr),
            capacity: towa_node_proto::v1::Capacity {
                vcpus: self.vcpus,
                memory_bytes: 64 * 1024 * MIB as u64,
                disk_bytes: 1024 * 1024 * MIB as u64,
                machines: self.machines,
            },
            operation_retention: self.operation_retention,
            storage_poll: Duration::from_millis(50),
            ..NodeConfig::default()
        };
        let (runtime, images, dir, addr, kanata) = (
            self.runtime.clone(),
            self.images.clone(),
            self.dir.path().to_owned(),
            self.addr,
            self.kanata.clone(),
        );
        let refuse = RefuseEgressLayer(
            self.refuse_egress.clone(),
            self.refused_egress.clone(),
            self.refuse_delay_ms.clone(),
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let store = Store::open(&dir.join("node.db")).unwrap();
            let mut cfg = cfg;
            if let Some(k) = kanata {
                // Its own connection to the node's store, as the process opens it.
                let egress =
                    towa_node::egress::Egress::open(k, Store::open(&dir.join("node.db")).unwrap())
                        .unwrap();
                cfg.egress = Some(towa_node::node::EgressSettings {
                    egress,
                    link_prefix: "tw".into(),
                    ca_pem: b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n"
                        .to_vec(),
                    internal_host: "proxy.internal".into(),
                    tables: vec![],
                });
            }
            let runtime: Arc<dyn towa_node::runtime::Runtime> = runtime;
            let node = Node::start(store, vec![runtime], images, cfg)
                .await
                .unwrap();
            let svc = NodeService::new(node.clone()).into_server();
            let data = towa_node::data::DataService::new(
                node.clone(),
                vec![signing_key().verifying_key()],
            )
            .into_server();
            let mut listener = None;
            for _ in 0..50 {
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(l) => {
                        listener = Some(l);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
            let listener = listener.expect("the node's address is free again");
            let _ = ready_tx.send(());
            let _ = tonic::transport::Server::builder()
                .layer(refuse)
                .add_service(svc)
                .add_service(data)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
            drop(node);
        });
        ready_rx.await.unwrap();
        self.rt = Some(rt);
    }

    /// towa-node goes away; its machines stay (they are not its children).
    pub async fn down(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
        // The store's file is closed once the dropped tasks are gone.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
}

/// Refuses PutEgress while its flag is set (`TestNode::refuse_egress`), and counts the
/// refusals (`TestNode::refused_egress`).
#[derive(Clone)]
struct RefuseEgressLayer(
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicU64>,
);

impl<S> tower::Layer<S> for RefuseEgressLayer {
    type Service = RefuseEgress<S>;
    fn layer(&self, inner: S) -> RefuseEgress<S> {
        RefuseEgress {
            inner,
            refuse: self.0.clone(),
            refused: self.1.clone(),
            delay_ms: self.2.clone(),
        }
    }
}

#[derive(Clone)]
struct RefuseEgress<S> {
    inner: S,
    refuse: Arc<std::sync::atomic::AtomicBool>,
    refused: Arc<std::sync::atomic::AtomicUsize>,
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl<S, B> tower::Service<axum::http::Request<B>> for RefuseEgress<S>
where
    S: tower::Service<axum::http::Request<B>, Response = axum::http::Response<tonic::body::Body>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: axum::http::Request<B>) -> Self::Future {
        if self.refuse.load(std::sync::atomic::Ordering::SeqCst)
            && req.uri().path() == "/towa.node.v1.Node/PutEgress"
        {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let refused = tonic::Status::resource_exhausted("refused by the test").into_http();
            let delay =
                Duration::from_millis(self.delay_ms.load(std::sync::atomic::Ordering::SeqCst));
            return Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(refused)
            });
        }
        Box::pin(self.inner.call(req))
    }
}

/// `control::Config::egress_retry` in the tests: ten of their resyncs.
pub const EGRESS_RETRY: Duration = Duration::from_secs(2);

pub struct TestApi {
    pub db: Db,
    pub url: String,
    addr: SocketAddr,
    rt: Option<tokio::runtime::Runtime>,
    /// Event streams open now.
    pub streams: Arc<std::sync::atomic::AtomicUsize>,
    pub http: reqwest::Client,
    pub token: String,
    /// `AppState::max_grant_secs` from the next `up`.
    pub max_grant_secs: Option<u64>,
}

impl TestApi {
    /// towa-api on `db`, with the first operator's token.
    pub async fn start(db: Db) -> TestApi {
        let (_, token) = towa_api::auth::bootstrap(&db, "admin").await.unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let mut a = TestApi {
            db,
            url: format!("http://{addr}"),
            addr,
            rt: None,
            streams: Default::default(),
            http: reqwest::Client::new(),
            token: token.token,
            max_grant_secs: None,
        };
        a.up().await;
        a
    }

    /// towa-api on a runtime of its own: `down` drops the server, its
    /// connections and the control loop, as a process that dies.
    pub async fn up(&mut self) {
        let (db, addr) = (self.db.clone(), self.addr);
        let state = AppState::new(db.clone())
            .with_signing_key(signing_key())
            .with_egress(towa_api::egress::Settings {
                env_refs: vec!["KANATA_SECRET_".into()],
                ..Default::default()
            })
            .with_broker(test_broker())
            .with_webhooks(test_webhooks())
            .with_logins(test_logins())
            .with_max_grant_secs(self.max_grant_secs);
        self.streams = state.streams.clone();
        let broker = state.broker.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let _hooks = towa_api::webhooks::spawn(db.clone(), test_webhooks(), broker.clone());
            let _logins = towa_api::logins::spawn(db.clone(), test_logins(), broker);
            let _control = control::spawn(
                db.clone(),
                control::Config {
                    resync: Duration::from_millis(200),
                    connect_timeout: Duration::from_secs(1),
                    max_backoff: Duration::from_millis(500),
                    egress_retry: EGRESS_RETRY,
                },
            );
            let mut listener = None;
            for _ in 0..50 {
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(l) => {
                        listener = Some(l);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
            let listener = listener.unwrap();
            let _ = ready_tx.send(());
            let _ = axum::serve(listener, router(state)).await;
        });
        ready_rx.await.unwrap();
        self.rt = Some(rt);
    }

    pub async fn down(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    pub async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(token);
        if let Some(k) = key {
            r = r.header("Idempotency-Key", k);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    pub async fn get(&self, path: &str) -> Value {
        let (s, v) = self
            .call(&self.token, reqwest::Method::GET, path, None, None)
            .await;
        assert_eq!(s, 200, "GET {path}: {v}");
        v
    }

    pub async fn post(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self
            .call(
                &self.token,
                reqwest::Method::POST,
                path,
                Some(key),
                Some(body),
            )
            .await;
        assert!((200..300).contains(&s), "POST {path}: {s} {v}");
        v
    }

    pub async fn patch(&self, path: &str, body: Value) -> Value {
        let (s, v) = self
            .call(&self.token, reqwest::Method::PATCH, path, None, Some(body))
            .await;
        assert!((200..300).contains(&s), "PATCH {path}: {s} {v}");
        v
    }

    /// Polls `path` until `f` holds.
    pub async fn wait(&self, what: &str, path: &str, f: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let (_, v) = self
                .call(&self.token, reqwest::Method::GET, path, None, None)
                .await;
            if f(&v) {
                return v;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}: {v}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A node, a registry, a project, a ready image and a template: what
    /// machines need.
    pub async fn setup(&self, node: &TestNode) -> Setup {
        let n = self
            .post(
                "/v1/nodes",
                "node-1",
                json!({"name": "n1", "endpoint": node.endpoint()}),
            )
            .await;
        let node_id = n["id"].as_str().unwrap().to_owned();
        self.wait("the node's hello", &format!("/v1/nodes/{node_id}"), |v| {
            !v["hello"].is_null()
        })
        .await;
        let (s, _) = self
            .call(
                &self.token,
                reqwest::Method::PUT,
                "/v1/registries/registry.example",
                None,
                None,
            )
            .await;
        assert_eq!(s, 204);
        let p = self
            .post("/v1/projects", "project-1", json!({"name": "p"}))
            .await;
        let project = p["id"].as_str().unwrap().to_owned();
        let i = self
            .post(
                &format!("/v1/projects/{project}/images"),
                "image-1",
                json!({"name": "base", "reference": "registry.example/base:1"}),
            )
            .await;
        let image = i["image"]["id"].as_str().unwrap().to_owned();
        self.wait("the image", &format!("/v1/images/{image}"), |v| {
            v["state"] == "ready"
        })
        .await;
        let t = self
            .post(
                &format!("/v1/projects/{project}/templates"),
                "template-1",
                json!({"name": "small", "image": "base", "runtime_class": CLASS,
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
            )
            .await;
        Setup {
            node: node_id,
            project,
            image,
            template: t["id"].as_str().unwrap().to_owned(),
        }
    }
}

pub struct Setup {
    pub node: String,
    pub project: String,
    pub image: String,
    pub template: String,
}

pub fn observed(m: &Value, phase: &str, generation: i64) -> bool {
    m["observed"]["phase"] == phase && m["observed"]["generation"] == generation
}

impl Drop for TestNode {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for TestApi {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}
