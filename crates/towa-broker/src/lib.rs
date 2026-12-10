//! towa-broker: kanata's `grpc` secret source for the values towa holds (ADR 6). kanata asks
//! for a Credential's value for one of its clients (a machine); the answer is checked against
//! the database on every call (towa_api::broker).

use std::sync::Arc;
use std::time::Duration;

use towa_api::broker::{Broker, Refusal, Resolved, resolve};
use towa_api::db::Db;

pub mod proto {
    tonic::include_proto!("kanata.broker.v2");
}

use proto::broker_server::{Broker as BrokerService, BrokerServer};
use proto::{Resolution, RewriteRequest, RewriteResponse, Target, Value};

pub struct Service {
    db: Db,
    broker: Arc<Broker>,
    /// How long kanata may keep a value: short, so that a value replaced or a binding gone
    /// is not used for long even where no new configuration reaches kanata.
    ttl: Duration,
}

impl Service {
    pub fn new(db: Db, broker: Broker, ttl: Duration) -> Service {
        Service {
            db,
            broker: Arc::new(broker),
            ttl,
        }
    }

    pub fn server(self) -> BrokerServer<Service> {
        BrokerServer::new(self)
    }
}

#[tonic::async_trait]
impl BrokerService for Service {
    async fn resolve(
        &self,
        request: tonic::Request<Target>,
    ) -> Result<tonic::Response<Resolution>, tonic::Status> {
        let t = request.into_inner();
        let out = resolve(&self.db, &self.broker, &t.r#ref, &t.client)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "the database");
                tonic::Status::unavailable("towa-broker cannot read its database")
            })?;
        let answer = match out {
            Resolved::Value(fields) => {
                tracing::info!(credential = %t.r#ref, machine = %t.client, "resolved");
                Resolution {
                    value: Some(Value {
                        fields: fields.into_iter().collect(),
                        expires_at: None,
                    }),
                    reason: String::new(),
                    ttl: Some(prost_types::Duration {
                        seconds: self.ttl.as_secs() as i64,
                        nanos: 0,
                    }),
                    response: None,
                }
            }
            Resolved::Refused(why) => {
                if why == Refusal::Unreadable {
                    tracing::error!(credential = %t.r#ref, machine = %t.client, reason = why.as_str(), "refused");
                } else {
                    tracing::warn!(credential = %t.r#ref, machine = %t.client, reason = why.as_str(), "refused");
                }
                Resolution {
                    value: None,
                    reason: why.as_str().to_owned(),
                    ttl: None,
                    response: None,
                }
            }
        };
        Ok(tonic::Response::new(answer))
    }

    async fn rewrite(
        &self,
        _request: tonic::Request<RewriteRequest>,
    ) -> Result<tonic::Response<RewriteResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "towa-broker rewrites nothing yet (OAuth exchanges are a later stage)",
        ))
    }
}
