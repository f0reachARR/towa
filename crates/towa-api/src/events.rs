//! Events: numbered records in the database, read again by cursor
//! (docs/design/api.md, "Event").
//!
//! The number is taken from a counter row at the end of the writing
//! transaction: the row serializes writers, so numbers commit in order and a
//! reader at `seq > cursor` never skips one (tests/dialect.rs).

use serde::Serialize;
use serde_json::Value;
use sqlx::Row;

use crate::db::{Counter, Tx, now_ms};

crate::str_enum! {
    /// What happened: an event's `kind`.
    pub enum EventKind {
        CredentialCreated = "credential.created",
        /// A login outside the machine made the Credential, or gave it a new value (stage 2g).
        CredentialLoginCompleted = "credential.login_completed",
        /// The refresh token was refused: the access token is good until it expires, no longer.
        CredentialLoginExpired = "credential.login_expired",
        /// A login ended without a token: denied, its code expired, or refused otherwise.
        CredentialLoginFailed = "credential.login_failed",
        /// A refresh succeeded after `credential.login_refresh_failing`: the value is given again.
        CredentialLoginRecovered = "credential.login_recovered",
        /// The access token expired while its refreshes failed for want of an answer: no value
        /// until one succeeds (still tried), once until then.
        CredentialLoginRefreshFailing = "credential.login_refresh_failing",
        CredentialLoginStarted = "credential.login_started",
        CredentialRevoked = "credential.revoked",
        EgressDenialsLost = "egress.denials_lost",
        EgressDenialsSuppressed = "egress.denials_suppressed",
        EgressResourceChanged = "egress.resource_changed",
        EgressResourceDeleted = "egress.resource_deleted",
        /// Stage 1g: an image is being made from a stopped machine's disk.
        ImageCommitting = "image.committing",
        ImageDeleteFailed = "image.delete_failed",
        ImageDeleted = "image.deleted",
        ImageDeleting = "image.deleting",
        ImageFailed = "image.failed",
        ImageImporting = "image.importing",
        ImageReady = "image.ready",
        /// A tag now names an image (it may have named another before).
        ImageTagged = "image.tagged",
        ImageUntagged = "image.untagged",
        LeaseCreated = "lease.created",
        LeaseReleased = "lease.released",
        LeaseRenewed = "lease.renewed",
        /// No lease held it and it was idle for its `idle_suspend_secs` (stage 1f).
        MachineAutoSuspended = "machine.auto_suspended",
        /// Its image could not be restored, and its restore policy let it boot afresh.
        MachineColdBooted = "machine.cold_booted",
        MachineConnect = "machine.connect",
        MachineCreated = "machine.created",
        MachineDeclarationFailed = "machine.declaration_failed",
        MachineDeleted = "machine.deleted",
        MachineDesired = "machine.desired",
        MachineEgressChanged = "machine.egress_changed",
        MachineEgressDenied = "machine.egress_denied",
        MachineEgressGrantRevoked = "machine.egress_grant_revoked",
        /// The machine's node applied the configuration with the grant: a retry passes.
        MachineEgressGrantApplied = "machine.egress_grant_applied",
        /// The grant's time came; the node takes it out by itself.
        MachineEgressGrantExpired = "machine.egress_grant_expired",
        MachineEgressGranted = "machine.egress_granted",
        MachineObserved = "machine.observed",
        MachineRejected = "machine.rejected",
        /// Back from suspended, as it ran.
        MachineRestored = "machine.restored",
        /// Its tree's list of who may operate it changed (stage 2f): the new list.
        MachineSharedWithChanged = "machine.shared_with_changed",
        NodeCreated = "node.created",
        NodeEgressDenied = "node.egress_denied",
        NodeMismatch = "node.mismatch",
        NodeRegistered = "node.registered",
        /// Its storage is almost full or takes no writes: no new machines, images or suspends.
        NodeStorageLow = "node.storage_low",
        /// Its storage takes new work again.
        NodeStorageRecovered = "node.storage_recovered",
        NodeUnknownMachine = "node.unknown_machine",
        /// An operator registered or changed an OAuth App to log in to (stage 2g).
        OauthAppChanged = "oauth_app.changed",
        OauthAppDeleted = "oauth_app.deleted",
        PrincipalCreated = "principal.created",
        ProjectChanged = "project.changed",
        ProjectCreated = "project.created",
        ProjectMemberRemoved = "project.member_removed",
        ProjectMemberSet = "project.member_set",
        RegistryAllowed = "registry.allowed",
        RegistryDisallowed = "registry.disallowed",
        /// An operator registered or changed which outside brokers may name a secret source on
        /// the source API (stage 2h).
        SourceClientChanged = "source_client.changed",
        SourceClientDeleted = "source_client.deleted",
        TemplateCreated = "template.created",
        TemplateDeleted = "template.deleted",
        TokenCreated = "token.created",
        TokenRevoked = "token.revoked",
        WebhookChanged = "webhook.changed",
        WebhookCreated = "webhook.created",
        WebhookDeleted = "webhook.deleted",
        /// It failed for the operator's `disable_after_secs`: no more deliveries until enabled.
        WebhookDisabled = "webhook.disabled",
    }
}

/// Who caused an event, when a request did.
#[derive(Clone, Debug, Default)]
pub struct Actor {
    pub authority: Option<String>,
    pub holder: Option<String>,
    pub token: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: i64,
    pub time_ms: i64,
    pub project: Option<String>,
    pub kind: String,
    pub subject: String,
    pub data: Value,
    pub authority: Option<String>,
    pub holder: Option<String>,
    pub token: Option<String>,
}

/// Writes an event in `tx`. Call it last in the transaction, and wake the
/// readers (`Db::events`) after the commit.
pub async fn emit(
    tx: &mut Tx<'_>,
    project: Option<&str>,
    kind: EventKind,
    subject: &str,
    data: Value,
    actor: &Actor,
) -> Result<i64, sqlx::Error> {
    let seq: i64 = sqlx::query("UPDATE counters SET n = n + 1 WHERE id = $1 RETURNING n")
        .bind(Counter::Events.as_str())
        .fetch_one(&mut **tx)
        .await?
        .get(0);
    sqlx::query(
        "INSERT INTO events (seq, time_ms, project, kind, subject, data, authority, holder, token) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(seq)
    .bind(now_ms())
    .bind(project)
    .bind(kind.as_str())
    .bind(subject)
    .bind(data.to_string())
    .bind(actor.authority.as_deref())
    .bind(actor.holder.as_deref())
    .bind(actor.token.as_deref())
    .execute(&mut **tx)
    .await?;
    Ok(seq)
}

/// An event of no request's (the control loop's, a worker's), kept to be written once every
/// other write of its transaction is done (`emit_all`).
#[derive(Clone, Debug)]
pub struct Pending {
    pub project: Option<String>,
    pub kind: EventKind,
    pub subject: String,
    pub data: Value,
}

impl Pending {
    pub fn new(project: Option<&str>, kind: EventKind, subject: &str, data: Value) -> Pending {
        Pending {
            project: project.map(str::to_owned),
            kind,
            subject: subject.to_owned(),
            data,
        }
    }
}

/// Writes the events, in order, last in `tx`: the events' counter row is taken after every
/// other row the transaction writes, as in every transaction, so that two never wait for each
/// other's rows.
pub async fn emit_all(tx: &mut Tx<'_>, events: Vec<Pending>) -> Result<(), sqlx::Error> {
    for e in events {
        emit(
            tx,
            e.project.as_deref(),
            e.kind,
            &e.subject,
            e.data,
            &Actor::default(),
        )
        .await?;
    }
    Ok(())
}

pub(crate) fn from_row(r: &sqlx::any::AnyRow) -> Event {
    Event {
        seq: r.get("seq"),
        time_ms: r.get("time_ms"),
        project: r.get("project"),
        kind: r.get("kind"),
        subject: r.get("subject"),
        data: serde_json::from_str(&r.get::<String, _>("data")).unwrap_or(Value::Null),
        authority: r.get("authority"),
        holder: r.get("holder"),
        token: r.get("token"),
    }
}
