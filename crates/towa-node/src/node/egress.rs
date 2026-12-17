//! Egress: machines that go out through kanata, and the node's egress configuration.

use std::sync::Arc;

use towa_node_proto::v1::{EgressMode, ErrorDetail, ErrorKind, MachineSpec, event};

use super::status::node_status;
use super::{EgressSettings, Node, err, internal};
use crate::runtime::{Failure, Runtime};
use crate::store::MachineRecord;

/// Why a machine's egress check did not pass.
pub(super) enum Check {
    /// The guest, or kanata behind it, could not be asked.
    Unanswered(Failure),
    /// The answer shows that kanata does not take the machine's traffic as its own.
    Failed(Failure),
}

impl Check {
    pub(super) fn into_failure(self) -> Failure {
        match self {
            Check::Unanswered(f) | Check::Failed(f) => f,
        }
    }
}

/// Stops a machine whose egress did not pass its check.
async fn stop_unconfined(rt: &Arc<dyn Runtime>, id: &str) {
    if let Err(s) = rt.stop(id).await {
        tracing::warn!(machine = %id, error = %s.detail.message, "stopping after a failed egress check");
    }
}

/// The first of `tables` (`family name`) that the host has not loaded, asking nftables once
/// for the names of its tables (not their rules).
async fn missing_table(tables: &[String]) -> Option<String> {
    if tables.is_empty() {
        return None;
    }
    let listed = match tokio::process::Command::new("nft")
        .args(["list", "tables"])
        .output()
        .await
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    };
    first_missing(tables, &listed).map(str::to_owned)
}

/// The first of `tables` not among the lines of `nft list tables` (`table <family> <name>`).
fn first_missing<'a>(tables: &'a [String], listed: &str) -> Option<&'a str> {
    let loaded: Vec<Vec<&str>> = listed
        .lines()
        .filter_map(|l| l.trim().strip_prefix("table "))
        .map(|l| l.split_whitespace().collect())
        .collect();
    tables
        .iter()
        .find(|t| !loaded.contains(&t.split_whitespace().collect()))
        .map(String::as_str)
}

impl Node {
    /// The node's egress, if the machine goes out through it.
    pub(super) fn egress_of(&self, spec: &MachineSpec) -> Option<&EgressSettings> {
        let managed = spec.network.as_ref().map(|n| n.mode()) == Some(EgressMode::Managed);
        if managed {
            self.inner.config.egress.as_ref()
        } else {
            None
        }
    }

    /// The host's rules are there and kanata has the machine as a client. None while the
    /// egress configuration does not name the machine.
    pub(super) async fn egress_attach(
        &self,
        e: &EgressSettings,
        id: &str,
    ) -> Result<Option<crate::runtime::Net>, Failure> {
        if let Some(t) = missing_table(&e.tables).await {
            return Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                format!("the nftables table {t} is not loaded: machines with egress do not start"),
            ));
        }
        Ok(e.egress.attach(id).await?.map(|addr| crate::runtime::Net {
            addr,
            link_prefix: e.link_prefix.clone(),
        }))
    }

    /// A running machine with egress not checked under this process: configured and checked
    /// again (see `egress_checked`). One found running when this process started ran before,
    /// so it is stopped only on evidence that kanata does not take its traffic as its own (no
    /// address, another client's name, an agent without egress); while the guest or kanata
    /// cannot be asked, it keeps running and the check is tried again with the reconciler's
    /// backoff. Its traffic stays fail-closed meanwhile: the host drops what kanata's
    /// interception does not take. Any other (started under this process, its check or its
    /// stop failed) is stopped on any failure, as just after a start.
    pub(super) async fn egress_recheck(
        &self,
        rt: &Arc<dyn Runtime>,
        record: &MachineRecord,
    ) -> Result<(), Failure> {
        let id = record.id();
        let Some(e) = self.egress_of(&record.spec) else {
            return Ok(());
        };
        if self.inner.egress_checked.lock().unwrap().contains(id) {
            return Ok(());
        }
        let Some(addr) = e.egress.address(id) else {
            // Running with egress but without an address: it cannot have gone out. Stopped, and
            // started again through the usual steps.
            rt.stop(id).await?;
            return Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                "a machine with egress ran without an address",
            ));
        };
        match self.egress_check(rt, e, id, addr).await {
            Ok(()) => Ok(()),
            Err(Check::Unanswered(f)) if self.state().found_running.contains(id) => {
                tracing::warn!(machine = %id, error = %f.detail.message, "the egress of a running machine cannot be checked now; it keeps running and is checked again");
                Err(f)
            }
            Err(Check::Unanswered(f) | Check::Failed(f)) => {
                stop_unconfined(rt, id).await;
                Err(f)
            }
        }
    }

    /// Configures the guest of a machine just started with egress, and checks from inside that
    /// kanata takes its traffic as the machine's. On any failure the machine is stopped: it is
    /// not running until this holds.
    pub(super) async fn egress_configure(
        &self,
        rt: &Arc<dyn Runtime>,
        e: &EgressSettings,
        id: &str,
        addr: crate::egress::Address,
    ) -> Result<(), Failure> {
        let r = self.egress_check(rt, e, id, addr).await;
        if r.is_err() {
            stop_unconfined(rt, id).await;
        }
        r.map_err(Check::into_failure)
    }

    /// `egress_configure` without the stop.
    pub(super) async fn egress_check(
        &self,
        rt: &Arc<dyn Runtime>,
        e: &EgressSettings,
        id: &str,
        addr: crate::egress::Address,
    ) -> Result<(), Check> {
        use towa_guest_proto::v1 as guest;
        let check = async {
            let caps = rt.guest_capabilities(id).await.map_err(Check::Unanswered)?;
            if !caps
                .iter()
                .any(|c| c == towa_guest_proto::capability::EGRESS)
            {
                return Err(Check::Failed(Failure::permanent(
                    ErrorKind::Unsupported,
                    "the guest agent does not know egress (too old)",
                )));
            }
            let reply = rt
                .configure(
                    id,
                    guest::ConfigureRequest {
                        // gVisor's netstack takes its address from the sandbox's netns.
                        network: rt.guest_sets_network().then(|| guest::Network {
                            address_cidr: crate::egress::GUEST_CIDR.into(),
                            gateway: crate::egress::GUEST_GATEWAY.into(),
                            mtu: 0,
                        }),
                        dns: Some(guest::Dns {
                            nameservers: vec![addr.host().to_string()],
                            search: vec![],
                        }),
                        ca: Some(guest::CaBundle {
                            pem: e.ca_pem.clone(),
                        }),
                        egress_proxy: e.internal_host.clone(),
                        ..Default::default()
                    },
                )
                .await
                // The guest, or kanata behind it (whoami), did not answer.
                .map_err(Check::Unanswered)?;
            if reply.egress_client != id {
                return Err(Check::Failed(Failure::retry(
                    ErrorKind::NodeUnhealthy,
                    format!(
                        "kanata takes the machine's traffic as {:?}, not as the machine: \
                         is the interception in place?",
                        reply.egress_client
                    ),
                )));
            }
            Ok(())
        };
        check.await?;
        self.inner
            .egress_checked
            .lock()
            .unwrap()
            .insert(id.to_owned());
        Ok(())
    }

    // ---- egress ----

    /// Takes the node's egress configuration.
    /// Emits the node's status when the egress status differs from `last`.
    pub(super) fn egress_status_changed(
        &self,
        last: &mut Option<towa_node_proto::v1::EgressStatus>,
    ) {
        let Some(e) = &self.inner.config.egress else {
            return;
        };
        let now = e.egress.status();
        if last.as_ref() == Some(&now) {
            return;
        }
        *last = Some(now);
        let mut st = self.state();
        let revision = match self.store().bump() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "telling the egress status");
                return;
            }
        };
        let status = node_status(&st, &self.inner.config);
        Self::emit(&mut st, revision, event::Object::Node(status));
    }

    pub fn put_egress(
        &self,
        config: towa_node_proto::v1::EgressConfig,
    ) -> Result<u64, ErrorDetail> {
        let Some(e) = &self.inner.config.egress else {
            return Err(err(
                ErrorKind::Unsupported,
                "the node has no egress (kanata) configured",
            ));
        };
        let v = e
            .egress
            .put(config)
            .map_err(|m| err(ErrorKind::InvalidSpec, m))?;
        // Machines waiting for it go on: those with egress that do not run (a running one
        // needs nothing new from it).
        self.wake_where(|r, phase| {
            self.egress_of(&r.spec).is_some() && phase != Some(towa_node_proto::v1::Phase::Running)
        });
        let mut st = self.state();
        let revision = match self.store().bump() {
            Ok(r) => r,
            Err(e) => return Err(internal(e)),
        };
        let status = node_status(&st, &self.inner.config);
        Self::emit(&mut st, revision, event::Object::Node(status));
        Ok(v)
    }

    /// Denials kanata kept, after a cursor.
    pub async fn read_denials(
        &self,
        req: towa_node_proto::v1::ReadDenialsRequest,
    ) -> Result<towa_node_proto::v1::ReadDenialsResponse, ErrorDetail> {
        let Some(e) = &self.inner.config.egress else {
            return Err(err(
                ErrorKind::Unsupported,
                "the node has no egress (kanata) configured",
            ));
        };
        let limit = if req.limit == 0 {
            100
        } else {
            req.limit.min(1000)
        };
        let page = e
            .egress
            .kanata()
            .denials(req.after, limit, req.wait_secs.min(60))
            .await
            .map_err(|m| err(ErrorKind::Internal, m))?;
        let store = page["store"].as_str().unwrap_or_default().to_owned();
        let records = page["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| towa_node_proto::v1::Denial {
                seq: r["seq"].as_u64().unwrap_or(0),
                at_unix_ms: r["at_ms"].as_i64().unwrap_or(0),
                client: r["client"].as_str().unwrap_or_default().to_owned(),
                record_json: r["record"].to_string(),
            })
            .collect();
        Ok(towa_node_proto::v1::ReadDenialsResponse {
            store,
            oldest: page["oldest"].as_u64().unwrap_or(0),
            next: page["next"].as_u64().unwrap_or(req.after),
            records,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_found_in_one_listing() {
        let listed = "table inet kanata\ntable inet towa-egress\ntable ip nat\n";
        let want = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            first_missing(&want(&["inet kanata", "inet  towa-egress"]), listed),
            None
        );
        assert_eq!(
            first_missing(&want(&["inet kanata", "ip towa-egress"]), listed),
            Some("ip towa-egress")
        );
        assert_eq!(
            first_missing(&want(&["inet kanata"]), ""),
            Some("inet kanata")
        );
    }
}
