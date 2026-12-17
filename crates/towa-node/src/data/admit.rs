//! What every data plane call does before it relays: the token, the machine's count of
//! streams, the first message, and the machine's guest.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tonic::metadata::MetadataMap;
use tonic::transport::Channel;
use tonic::{Status, Streaming};
use towa_guest_proto::v1::guest_client::GuestClient;
use towa_node_proto::data_token;
use towa_node_proto::v1::{ErrorDetail, ErrorKind};

use super::{DataService, MAX_PORT_STREAMS, MAX_STREAMS};

/// Open streams per machine.
pub(super) type Counts = Arc<Mutex<HashMap<String, usize>>>;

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
#[derive(Clone, Copy)]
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

impl DataService {
    /// The token allows `op` on this node, for the machine it names. For a stream, whose
    /// machine is named by its first message: checked before that is read.
    pub(super) fn token(
        &self,
        metadata: &MetadataMap,
        op: data_token::Op,
    ) -> Result<data_token::Claims, Status> {
        let given = metadata
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| unauthenticated("a token is required".into()))?;
        let claims =
            data_token::verify_any_machine(&self.keys, given, self.node.node_id(), op, now_ms())
                .map_err(|r| unauthenticated(r.to_string()))?;
        tracing::info!(machine = %claims.machine, op = %op, token = %claims.token, authority = %claims.authority, "data plane stream");
        Ok(claims)
    }

    /// A stream's token, and its count against the token's machine: before its first message.
    pub(super) fn admit_stream(
        &self,
        metadata: &MetadataMap,
        op: data_token::Op,
        pool: Pool,
    ) -> Result<(data_token::Claims, Open), Status> {
        let claims = self.token(metadata, op)?;
        let opened = self.count(&claims.machine, pool)?;
        Ok((claims, opened))
    }

    /// A call whose one message names `machine`: its token, then its count.
    pub(super) fn admit_call(
        &self,
        metadata: &MetadataMap,
        op: data_token::Op,
        machine: &str,
    ) -> Result<Open, Status> {
        let claims = self.token(metadata, op)?;
        same_machine(&claims, machine)?;
        self.count(machine, Pool::Streams)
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

    /// A call over the machine's kept connection failed with `status` (a node error): the
    /// connection is let go of if the guest could not be reached over it.
    pub(super) fn kept_failed(&self, machine: &str, status: Status) -> Status {
        if ErrorDetail::from_status(&status).map(|d| d.kind()) == Some(ErrorKind::GuestUnreachable)
        {
            self.node.forget_guest(machine);
        }
        status
    }
}
