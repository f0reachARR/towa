//! Which broker calls, and which secret sources it may name (docs/design/broker-api.md,
//! "待ち受けと認証"): the DNS names of its client certificate on the TCP listener, or the Unix
//! socket itself; and the operator's registration of each source (`/v1/source-clients`).

use sqlx::Row;

/// What a request comes over: fixed by the listener the service answers on, never guessed from
/// what a request carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// The Unix socket (0600): a broker of the same uid on the same host.
    Unix,
    /// TCP with TLS and a client certificate, which rustls verified against `client_ca`.
    Tls,
}

/// Who calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identity {
    Unix,
    /// The DNS names (SAN) of the client certificate, in lower case.
    Names(Vec<String>),
}

impl Identity {
    /// The caller of a request over `transport`. A TLS request without a certificate that
    /// reads has no names, so that it may name no source.
    pub fn of<T>(transport: Transport, request: &tonic::Request<T>) -> Identity {
        match transport {
            Transport::Unix => Identity::Unix,
            Transport::Tls => Identity::Names(
                request
                    .peer_certs()
                    .and_then(|certs| certs.first().map(names))
                    .unwrap_or_default(),
            ),
        }
    }
}

/// The DNS names of a certificate (the leaf), as it presents them, in lower case.
fn names(cert: &tonic::transport::CertificateDer<'static>) -> Vec<String> {
    match webpki::EndEntityCert::try_from(cert) {
        Ok(c) => c.valid_dns_names().map(str::to_ascii_lowercase).collect(),
        Err(_) => vec![],
    }
}

/// An operator's registration of a secret source: who may name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    pub names: Vec<String>,
    pub unix: bool,
    /// Taken anew at every write of the registration: a Watch opened under one closes once
    /// the source has another (or none).
    pub generation: i64,
}

impl Registration {
    pub fn permits(&self, who: &Identity) -> bool {
        match who {
            Identity::Unix => self.unix,
            Identity::Names(names) => names.iter().any(|n| self.names.contains(n)),
        }
    }
}

/// The registration of `source`, if any.
pub async fn registration(
    conn: &mut sqlx::AnyConnection,
    source: &str,
) -> Result<Option<Registration>, sqlx::Error> {
    let Some(r) =
        sqlx::query("SELECT names, unix, generation FROM source_clients WHERE source = $1")
            .bind(source)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(None);
    };
    Ok(Some(Registration {
        // Written by towa only; one that does not read names no one.
        names: serde_json::from_str(&r.get::<String, _>(0)).unwrap_or_default(),
        unix: r.get::<i64, _>(1) != 0,
        generation: r.get(2),
    }))
}

/// The registration of `source` if `who` may name it; `PERMISSION_DENIED` otherwise, the same
/// for a source without a registration as for one `who` is not in. towa-broker's source is
/// never named, even if a registration from before it became so is left.
pub async fn authorize(
    conn: &mut sqlx::AnyConnection,
    broker: &crate::broker::Broker,
    who: &Identity,
    source: &str,
) -> Result<Registration, tonic::Status> {
    if source == broker.source {
        return Err(denied());
    }
    match registration(conn, source)
        .await
        .map_err(super::unavailable)?
    {
        Some(r) if r.permits(who) => Ok(r),
        _ => Err(denied()),
    }
}

fn denied() -> tonic::Status {
    tonic::Status::permission_denied("this broker may not name the source")
}
