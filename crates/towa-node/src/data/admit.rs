//! What every data plane call does before it relays: the token, the machine's count of
//! streams, the first message, and the machine's guest.
//!
//! Served by towa-node, the token is checked and the call counted by [`AdmitLayer`] from the
//! headers, before tonic reads any message. A server without the layer (towa-api's tests) gets
//! the same checks from the handlers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ed25519_dalek::VerifyingKey;
use tonic::metadata::MetadataMap;
use tonic::transport::Channel;
use tonic::{Request, Status, Streaming};
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::data_token;
use towa_node_proto::v1::{ErrorDetail, ErrorKind};

pub use super::layer::AdmitLayer;
use super::{DataService, MAX_PORT_STREAMS, MAX_STREAMS};

/// Open streams per machine.
type Counts = Arc<Mutex<HashMap<String, usize>>>;

/// One open stream of a machine, counted while it lives.
pub(super) struct Open {
    open: Counts,
    machine: String,
}

/// Counts a new stream of `machine` in `counts`, if it has room under `max`.
fn count(counts: &Counts, machine: &str, max: usize, what: &str) -> Result<Open, Status> {
    let mut open = counts.lock().unwrap();
    let n = open.entry(machine.to_owned()).or_default();
    if *n >= max {
        return Err(ErrorDetail::new(
            ErrorKind::NoCapacity,
            format!("{machine} has {max} {what} open"),
        )
        .into());
    }
    *n += 1;
    Ok(Open {
        open: counts.clone(),
        machine: machine.to_owned(),
    })
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap();
        if let Some(n) = open.get_mut(&self.machine) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.machine);
            }
        }
    }
}

/// Which of a machine's bounds a stream counts against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pool {
    /// Exec and files.
    Streams,
    /// Forwarded port connections, apart (a browser's open connections keep no exec out).
    Ports,
}

/// How a call reaches the guest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Conn {
    /// A connection of its own: for a stream, so that its HTTP/2 window, when stalled, holds up
    /// nothing else of the machine.
    Own,
    /// The machine's kept connection: for a short call.
    Kept,
}

/// The token check and the counts, shared by the layer and the handlers.
#[derive(Clone)]
pub struct Admission {
    /// towa-api's public keys (more than one while keys are changed).
    keys: Arc<[VerifyingKey]>,
    node_id: String,
    open: Counts,
    ports: Counts,
}

/// A call the layer let in: its token's claims, and its count (taken by the handler, or
/// dropped with the request).
#[derive(Clone)]
pub(super) struct Admitted {
    claims: data_token::Claims,
    open: Arc<Mutex<Option<Open>>>,
}

impl Admission {
    pub(super) fn new(keys: Vec<VerifyingKey>, node_id: String) -> Self {
        Admission {
            keys: keys.into(),
            node_id,
            open: Counts::default(),
            ports: Counts::default(),
        }
    }

    /// The token (an `authorization` header's value) allows `op` on this node, for the machine
    /// it names.
    fn token(
        &self,
        header: Option<&str>,
        op: data_token::Op,
    ) -> Result<data_token::Claims, Status> {
        let given = header
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| unauthenticated("a token is required".into()))?;
        let claims = data_token::verify_any_machine(&self.keys, given, &self.node_id, op, now_ms())
            .map_err(|r| unauthenticated(r.to_string()))?;
        tracing::info!(machine = %claims.machine, op = %op, token = %claims.token, authority = %claims.authority, "data plane stream");
        Ok(claims)
    }

    fn count(&self, machine: &str, pool: Pool) -> Result<Open, Status> {
        match pool {
            Pool::Streams => count(&self.open, machine, MAX_STREAMS, "streams"),
            Pool::Ports => count(
                &self.ports,
                machine,
                MAX_PORT_STREAMS,
                "forwarded port connections",
            ),
        }
    }

    /// The token, then the count against the token's machine.
    pub(super) fn admit(
        &self,
        header: Option<&str>,
        op: data_token::Op,
        pool: Pool,
    ) -> Result<Admitted, Status> {
        let claims = self.token(header, op)?;
        let open = self.count(&claims.machine, pool)?;
        Ok(Admitted {
            claims,
            open: Arc::new(Mutex::new(Some(open))),
        })
    }
}

/// How long a stream may stay open before its first message. Its token was checked and it is
/// counted against the machine the token names meanwhile.
const FIRST_MESSAGE: std::time::Duration = std::time::Duration::from_secs(10);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) fn invalid(message: &str) -> Status {
    ErrorDetail::new(ErrorKind::InvalidArgument, message).into()
}

fn unauthenticated(message: String) -> Status {
    ErrorDetail::new(ErrorKind::Unauthenticated, message).into()
}

/// The machine a call's message names is the one its token is for.
pub(super) fn same_machine(claims: &data_token::Claims, machine: &str) -> Result<(), Status> {
    if claims.machine != machine {
        return Err(unauthenticated(
            data_token::Refusal::OtherMachine.to_string(),
        ));
    }
    Ok(())
}

/// Data towards the machine, in one message: at most `DATA_CHUNK_MAX`.
pub(super) fn check_chunk(len: usize) -> Result<(), Status> {
    if len > towa_node_proto::DATA_CHUNK_MAX {
        return Err(invalid(&format!(
            "data of {len} bytes: at most {} in one message",
            towa_node_proto::DATA_CHUNK_MAX
        )));
    }
    Ok(())
}

pub(super) async fn first_message<T>(input: &mut Streaming<T>) -> Result<Option<T>, Status> {
    match tokio::time::timeout(FIRST_MESSAGE, input.message()).await {
        Err(_) => Err(invalid("no first message within 10 s")),
        Ok(r) => r,
    }
}

fn bearer(metadata: &MetadataMap) -> Option<&str> {
    metadata.get("authorization").and_then(|v| v.to_str().ok())
}

impl DataService {
    /// The layer that checks tokens and counts calls before tonic reads their messages.
    pub fn admission(&self) -> AdmitLayer {
        AdmitLayer::new(self.admission.clone())
    }

    /// A call's token and its count against the token's machine: as the layer took them, or
    /// taken now.
    pub(super) fn admit_stream<T>(
        &self,
        req: &Request<T>,
        op: data_token::Op,
        pool: Pool,
    ) -> Result<(data_token::Claims, Open), Status> {
        if let Some(a) = req.extensions().get::<Admitted>()
            && let Some(open) = a.open.lock().unwrap().take()
        {
            return Ok((a.claims.clone(), open));
        }
        let a = self.admission.admit(bearer(req.metadata()), op, pool)?;
        let open = a.open.lock().unwrap().take().expect("just counted");
        Ok((a.claims, open))
    }

    /// A call whose one message names `machine`: admitted, and for that machine.
    pub(super) fn admit_call<T>(
        &self,
        req: &Request<T>,
        op: data_token::Op,
        machine: impl FnOnce(&T) -> &str,
    ) -> Result<Open, Status> {
        let (claims, open) = self.admit_stream(req, op, Pool::Streams)?;
        same_machine(&claims, machine(req.get_ref()))?;
        Ok(open)
    }

    /// The running machine's guest, if it can do `capability` (an older agent would silently
    /// ignore what it does not know), reached as `conn` says, and the image's user.
    pub(super) async fn ready(
        &self,
        machine: &str,
        capability: Option<&str>,
        conn: Conn,
    ) -> Result<(GuestClient<Channel>, String), Status> {
        let (rt, user) = self.node.running(machine)?;
        let kept = if capability.is_some() || conn == Conn::Kept {
            Some(self.node.guest(machine, &rt).await?)
        } else {
            None
        };
        if let (Some(cap), Some(g)) = (capability, &kept)
            && !g.can(cap)
        {
            return Err(ErrorDetail::new(
                ErrorKind::Unsupported,
                format!("the machine's guest agent cannot do {cap}"),
            )
            .into());
        }
        let channel = match (conn, kept) {
            (Conn::Kept, Some(g)) => g.channel,
            _ => rt
                .guest(machine)
                .await
                .map_err(|f| Status::from(f.detail))?,
        };
        Ok((GuestClient::new(channel), user))
    }

    /// A call to the machine's guest failed with `status` (a guest's, as `from_guest` turned
    /// it): what is kept of the guest is let go of if it could not be reached or did not know
    /// the call, so that a restarted or replaced agent is asked Hello again.
    pub(super) fn guest_failed(&self, machine: &str, status: Status) -> Status {
        if ErrorDetail::from_status(&status).map(|d| d.kind()) == Some(ErrorKind::GuestUnreachable)
        {
            self.node.forget_guest(machine);
        }
        status
    }
}
