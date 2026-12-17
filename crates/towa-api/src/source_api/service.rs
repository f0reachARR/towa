//! The `Source` service (docs/design/broker-api.md, "API"): `Check`, `List` and `Watch`, each
//! request authorized for its `source` first.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sqlx::Row;
use tokio::sync::{mpsc, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;

use super::assign::{Verdict, check_one, list};
use super::identity::{Identity, Transport, authorize};
use super::proto::source_server::{Source, SourceServer};
use super::proto::{CheckRequest, CheckResponse, ListRequest, ListResponse, Tick, WatchRequest};
use super::unavailable;
use crate::db::Db;
use crate::vault::Vault;

/// How often the counters are read for `Watch` (nothing tells towa-api of an egress change
/// that writes no event).
pub const POLL: Duration = Duration::from_secs(1);

/// How often a `Watch` sends its version again when nothing changed: a broker that hears
/// nothing for longer may take the stream as lost.
pub const HEARTBEAT: Duration = Duration::from_secs(30);

/// What the `Watch` streams follow, as last read: the counters, and each registration's
/// generation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// The egress version.
    pub egress: i64,
    /// Bumped at every write of a registration (`source_clients.generation` is its value), as
    /// read before `generations`: every registration written with a generation up to it is in
    /// them (it was committed before the counter could be read so).
    pub clients: i64,
    /// Each registered source's generation, read again only when `clients` changes.
    pub generations: Arc<BTreeMap<String, i64>>,
}

impl Counters {
    /// Whether the registration a `Watch` was opened under (`source` at `generation`) is
    /// changed or gone, as these counters say: only once they were read after it was
    /// written. Read before, they say nothing about it yet.
    fn registration_changed(&self, source: &str, generation: i64) -> bool {
        self.clients >= generation && self.generations.get(source) != Some(&generation)
    }
}

/// What the services on every listener share: the database, the binding key, and one reader of
/// the counters for all the `Watch` streams.
pub struct Shared {
    db: Db,
    broker: Arc<crate::broker::Broker>,
    counters: watch::Receiver<Counters>,
}

impl Shared {
    /// Starts the reader of the counters, which ends with the returned handle.
    pub fn start(
        db: Db,
        broker: Arc<crate::broker::Broker>,
    ) -> (Arc<Shared>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(Counters::default());
        let poller = tokio::spawn(poll(db.clone(), tx));
        (
            Arc::new(Shared {
                db,
                broker,
                counters: rx,
            }),
            poller,
        )
    }

    fn vault(&self) -> &Vault {
        &self.broker.vault
    }
}

/// The egress version and the registrations' counter, in one statement.
async fn read_counters(db: &Db) -> Result<(i64, i64), sqlx::Error> {
    let (mut egress, mut clients) = (0, 0);
    for r in sqlx::query("SELECT id, n FROM counters WHERE id = $1 OR id = $2")
        .bind(EGRESS)
        .bind(CLIENTS)
        .fetch_all(&db.pool)
        .await?
    {
        match r.get::<String, _>(0).as_str() {
            EGRESS => egress = r.get(1),
            _ => clients = r.get(1),
        }
    }
    Ok((egress, clients))
}

async fn read_generations(db: &Db) -> Result<BTreeMap<String, i64>, sqlx::Error> {
    Ok(sqlx::query("SELECT source, generation FROM source_clients")
        .fetch_all(&db.pool)
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect())
}

/// The counters' rows.
const EGRESS: &str = "egress";
pub(crate) const CLIENTS: &str = "source_clients";

/// One reader for every `Watch`. What it cannot read stays as last read, and is read again at
/// the next poll: no stream closes on a failure to read (only on a registration read to be
/// changed or gone).
async fn poll(db: Db, tx: watch::Sender<Counters>) {
    let mut every = tokio::time::interval(POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let mut now = tx.borrow().clone();
        match read_counters(&db).await {
            Ok((egress, clients)) => {
                now.egress = egress;
                if clients != now.clients {
                    match read_generations(&db).await {
                        Ok(g) => {
                            now.clients = clients;
                            now.generations = Arc::new(g);
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "the source API reading the registrations (again at the next poll)"
                        ),
                    }
                }
                tx.send_if_modified(|old| {
                    let changed = *old != now;
                    *old = now;
                    changed
                });
            }
            Err(e) => tracing::warn!(error = %e, "the source API reading the egress version"),
        }
        if tx.is_closed() {
            return;
        }
    }
}

pub struct Service {
    shared: Arc<Shared>,
    transport: Transport,
}

impl Service {
    pub fn server(shared: Arc<Shared>, transport: Transport) -> SourceServer<Service> {
        SourceServer::new(Service { shared, transport })
    }
}

type TickStream = Pin<Box<dyn Stream<Item = Result<Tick, tonic::Status>> + Send>>;

#[tonic::async_trait]
impl Source for Service {
    async fn check(
        &self,
        request: tonic::Request<CheckRequest>,
    ) -> Result<tonic::Response<CheckResponse>, tonic::Status> {
        let who = Identity::of(self.transport, &request);
        let r = request.into_inner();
        let mut conn = self.shared.db.pool.acquire().await.map_err(unavailable)?;
        authorize(&mut conn, &self.shared.broker, &who, &r.source).await?;
        let v = check_one(
            &mut conn,
            self.shared.vault(),
            &r.source,
            &r.r#ref,
            &r.client,
        )
        .await
        .map_err(unavailable)?;
        let status = v.status();
        let binding = match v {
            Verdict::Assigned(b) => b,
            _ => vec![],
        };
        Ok(tonic::Response::new(CheckResponse {
            status: status as i32,
            binding,
        }))
    }

    async fn list(
        &self,
        request: tonic::Request<ListRequest>,
    ) -> Result<tonic::Response<ListResponse>, tonic::Status> {
        let who = Identity::of(self.transport, &request);
        let r = request.into_inner();
        let mut tx = self.shared.db.begin().await.map_err(unavailable)?;
        authorize(&mut tx, &self.shared.broker, &who, &r.source).await?;
        // The version before the rows (crate::egress), as the nodes' configuration is read (and
        // from the same cache: this transaction writes nothing).
        let (version, w) = crate::egress::World::current(&self.shared.db, &mut tx)
            .await
            .map_err(|e| unavailable(e.message))?;
        tx.commit().await.map_err(unavailable)?;
        Ok(tonic::Response::new(ListResponse {
            version: version as u64,
            assignments: list(&w, self.shared.vault(), &r.source),
        }))
    }

    type WatchStream = TickStream;

    async fn watch(
        &self,
        request: tonic::Request<WatchRequest>,
    ) -> Result<tonic::Response<TickStream>, tonic::Status> {
        let who = Identity::of(self.transport, &request);
        let source = request.into_inner().source;
        let mut conn = self.shared.db.pool.acquire().await.map_err(unavailable)?;
        let reg = authorize(&mut conn, &self.shared.broker, &who, &source).await?;
        let version = crate::egress::version(&mut conn)
            .await
            .map_err(unavailable)?;
        drop(conn);
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(follow(
            self.shared.clone(),
            source,
            reg.generation,
            version,
            tx,
        ));
        Ok(tonic::Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// One `Watch`: the version it opened at, then each new one and again every `HEARTBEAT`;
/// closed when the source's registration is read to be changed or gone (`ABORTED`), or when
/// the service stops.
async fn follow(
    shared: Arc<Shared>,
    source: String,
    generation: i64,
    mut sent: i64,
    tx: mpsc::Sender<Result<Tick, tonic::Status>>,
) {
    let tick = |v: i64| Ok(Tick { version: v as u64 });
    if tx.send(tick(sent)).await.is_err() {
        return;
    }
    let mut counters = shared.counters.clone();
    // A write between the check at opening and now is already in them, if they were read
    // after it.
    if counters
        .borrow_and_update()
        .registration_changed(&source, generation)
    {
        let _ = tx.send(Err(registration_changed())).await;
        return;
    }
    let mut heartbeat =
        tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
    loop {
        tokio::select! {
            changed = counters.changed() => {
                if changed.is_err() {
                    return;
                }
                let now = counters.borrow_and_update().clone();
                if now.registration_changed(&source, generation) {
                    let _ = tx.send(Err(registration_changed())).await;
                    return;
                }
                // Only newer: a poll that began before the Watch opened may end after it.
                if now.egress > sent {
                    sent = now.egress;
                    if tx.send(tick(sent)).await.is_err() {
                        return;
                    }
                }
            }
            _ = heartbeat.tick() => {
                if tx.send(tick(sent)).await.is_err() {
                    return;
                }
            }
            _ = tx.closed() => return,
        }
    }
}

fn registration_changed() -> tonic::Status {
    tonic::Status::aborted("the source's registration changed: connect again")
}
