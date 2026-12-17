//! Egress on the node (docs/design/egress.md), with kanata in memory: the configuration from
//! towa-api, the machines' addresses and clients, grants that expire on the node, the check
//! from inside the guest, and denials read by cursor.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use towa_node::egress::fake::FakeKanata;
use towa_node_proto::v1::{
    EgressConfig, EgressMode, EgressRulesetRef, MachineEgress, NetworkSpec, PutEgressRequest,
    ReadDenialsRequest,
};

fn managed(id: &str, generation: u64, desired: DesiredState) -> MachineSpec {
    let mut s = spec(id, generation, desired);
    s.network = Some(NetworkSpec {
        mode: EgressMode::Managed as i32,
    });
    s
}

fn config(version: u64, machines: &[(&str, MachineEgress)]) -> EgressConfig {
    EgressConfig {
        version,
        shared_json: json!({
            "secret_sources": {"env": {"type": "env"}},
            "rulesets": {"web": {"allow": [{"hosts": ["example.com"]}]}},
            "profiles": {"web": {"rulesets": ["web"]}},
        })
        .to_string(),
        machines: machines
            .iter()
            .map(|(id, m)| (id.to_string(), m.clone()))
            .collect(),
    }
}

fn web() -> MachineEgress {
    MachineEgress {
        profile: "web".into(),
        ..Default::default()
    }
}

async fn put_egress(h: &mut Harness, c: EgressConfig) -> u64 {
    h.client
        .put_egress(PutEgressRequest { config: Some(c) })
        .await
        .unwrap()
        .into_inner()
        .version
}

async fn egress_harness() -> (Harness, Arc<FakeKanata>) {
    let kanata = Arc::new(FakeKanata::new());
    let mut h = Harness::with_config(egress_config(kanata.clone())).await;
    h.import("img").await;
    (h, kanata)
}

/// Polls until kanata's configuration satisfies `f`.
async fn kanata_until(kanata: &FakeKanata, what: &str, f: impl Fn(&FakeKanata) -> bool) {
    for _ in 0..400 {
        if f(kanata) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("kanata never had {what}: {:?}", kanata.config());
}

#[tokio::test]
async fn a_machine_with_egress_starts_once_kanata_has_it() {
    let (mut h, kanata) = egress_harness().await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    // The configuration does not name it yet: it waits.
    h.wait_machine("m1", "waiting for egress", |m| {
        m.conditions
            .iter()
            .any(|c| c.r#type == "Reconciling" && c.reason == "EgressPending")
    })
    .await;
    assert!(h.runtime.net_of("m1").is_none());

    let mut m = web();
    m.secrets.insert("web.token".into(), "cred-1".into());
    assert_eq!(put_egress(&mut h, config(1, &[("m1", m)])).await, 1);
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let clients = kanata.clients();
    assert_eq!(clients["m1"]["source"], "10.77.0.2/32");
    assert_eq!(clients["m1"]["profile"], "web");
    assert_eq!(clients["m1"]["secrets"]["web.token"], "cred-1");
    assert_eq!(
        kanata.config().unwrap()["rulesets"]["web"]["allow"][0]["hosts"][0],
        "example.com"
    );
    // The guest was set up and asked kanata who it is.
    let c = h.runtime.configured_with("m1").unwrap();
    assert_eq!(c.egress_proxy, "proxy.internal");
    assert_eq!(c.dns.unwrap().nameservers, ["10.77.0.1"]);
    assert_eq!(c.network.unwrap().address_cidr, "172.31.255.2/24");
    assert!(!c.ca.unwrap().pem.is_empty());
    assert_eq!(h.runtime.net_of("m1").unwrap().index, 0);
    // An older version changes nothing.
    assert_eq!(put_egress(&mut h, config(0, &[])).await, 1);
    let st = h.state().await;
    let e = st.node.unwrap().egress.unwrap();
    assert_eq!((e.version, e.applied_version, e.error.as_str()), (1, 1, ""));

    // Machines without egress stay out of kanata.
    h.put(spec("plain", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("plain", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert!(!kanata.clients().contains_key("plain"));
    assert!(h.runtime.configured_with("plain").is_none());
}

#[tokio::test]
async fn kanata_seeing_the_machine_as_another_client_keeps_it_from_running() {
    let (mut h, _kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.runtime.set_egress_client("m1", "someone-else");
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    let st = h
        .wait_machine("m1", "an error", |m| {
            m.error
                .as_ref()
                .is_some_and(|e| e.message.contains("someone-else"))
        })
        .await;
    assert_eq!(st.phase(), Phase::Stopped);
}

#[tokio::test]
async fn grants_expire_on_the_node_even_across_a_restart() {
    let (mut h, kanata) = egress_harness().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut m = web();
    m.rulesets = vec![
        EgressRulesetRef {
            name: "extra".into(),
            expires_unix_ms: 0,
        },
        EgressRulesetRef {
            name: "grant-1".into(),
            expires_unix_ms: now + 1500,
        },
    ];
    put_egress(&mut h, config(1, &[("m1", m)])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(
        kanata.clients()["m1"]["rulesets"],
        json!(["extra", "grant-1"])
    );
    // towa-node restarts (towa-api need not be there): the grant still goes on time.
    h.restart().await;
    kanata_until(&kanata, "the grant gone", |k| {
        k.clients()
            .get("m1")
            .is_some_and(|c| c["rulesets"] == json!(["extra"]))
    })
    .await;
    assert_eq!(
        h.runtime.net_of("m1").unwrap().index,
        0,
        "the address was kept"
    );
}

#[tokio::test]
async fn deleting_takes_the_client_out_before_the_address_goes() {
    let (mut h, kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web()), ("m2", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    h.put(managed("m1", 2, DesiredState::Deleted))
        .await
        .unwrap();
    h.wait_machine("m1", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    assert!(!kanata.clients().contains_key("m1"));
    // The address is free again: the next machine gets it.
    h.put(managed("m2", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m2", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(kanata.clients()["m2"]["source"], "10.77.0.2/32");
}

#[tokio::test]
async fn a_kanata_that_lost_its_generation_or_refuses_is_handled() {
    let (mut h, kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // kanata restarted with a new store: the node writes over it.
    kanata.lose_generation();
    let mut m = web();
    m.profile = "other".into();
    put_egress(&mut h, config(2, &[("m1", m)])).await;
    kanata_until(&kanata, "profile other", |k| {
        k.clients()["m1"]["profile"] == "other"
    })
    .await;
    // A refusal is reported, and applied once kanata takes it.
    kanata.state.lock().unwrap().refuse = Some("invalid".into());
    put_egress(&mut h, config(3, &[("m1", web())])).await;
    let st = h
        .wait_for("the refusal", |s| {
            s.node
                .as_ref()
                .and_then(|n| n.egress.as_ref())
                .is_some_and(|e| e.applied_version == 3 || !e.error.is_empty())
        })
        .await;
    let _ = st;
    kanata_until(&kanata, "profile web again", |k| {
        k.clients()["m1"]["profile"] == "web"
    })
    .await;
}

#[tokio::test]
async fn denials_are_read_by_cursor() {
    let (mut h, kanata) = egress_harness().await;
    let first = kanata.deny("m1", json!({"event": "request", "host": "blocked.example"}));
    let page = h
        .client
        .read_denials(ReadDenialsRequest {
            after: 0,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(page.store, "store-1");
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].seq, first);
    assert_eq!(page.records[0].client, "m1");
    assert!(page.records[0].record_json.contains("blocked.example"));
    // Waiting at the end: woken by the next one.
    let mut client = h.client.clone();
    let next = page.next;
    let wait = tokio::spawn(async move {
        client
            .read_denials(ReadDenialsRequest {
                after: next,
                wait_secs: 10,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    kanata.deny("m1", json!({"event": "connection"}));
    let page = wait.await.unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].seq, first + 1);
}

#[tokio::test]
async fn a_node_without_egress_refuses_it() {
    let mut h = Harness::new().await;
    let e = h
        .put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    let s = h
        .client
        .put_egress(PutEgressRequest {
            config: Some(config(1, &[])),
        })
        .await
        .unwrap_err();
    assert_eq!(
        ErrorDetail::from_status(&s).unwrap().kind(),
        ErrorKind::Unsupported
    );
}

/// kanata down while a machine is deleted: the runtime's delete is done, but the machine is
/// deleted (and may be forgotten) only once kanata has let go of it, and its address is free
/// again then, not leaked.
#[tokio::test]
async fn a_delete_kanata_did_not_take_is_finished_once_it_does() {
    let (mut h, kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web()), ("m2", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(h.runtime.net_of("m1").unwrap().index, 0);

    kanata.state.lock().unwrap().unreachable = true;
    h.put(managed("m1", 2, DesiredState::Deleted))
        .await
        .unwrap();
    h.wait_machine("m1", "the detach failing", |m| {
        m.error.as_ref().is_some_and(|e| e.message.contains("down"))
    })
    .await;
    let forget = h
        .client
        .forget_machine(towa_node_proto::v1::ForgetMachineRequest { id: "m1".into() })
        .await;
    assert!(forget.is_err(), "forgotten while kanata still had it");
    assert!(kanata.clients().contains_key("m1"));

    kanata.state.lock().unwrap().unreachable = false;
    h.wait_machine("m1", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    assert!(!kanata.clients().contains_key("m1"));
    h.client
        .forget_machine(towa_node_proto::v1::ForgetMachineRequest { id: "m1".into() })
        .await
        .unwrap();
    // The address came back.
    h.put(managed("m2", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m2", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(h.runtime.net_of("m2").unwrap().index, 0);
}

#[tokio::test]
async fn a_restart_while_kanata_cannot_be_asked_keeps_running_machines() {
    let (mut h, _kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let starts = h.runtime.starts();

    // towa-node restarts while the guest cannot read kanata's whoami.
    h.flaky.set_configure_fails(true);
    h.restart().await;
    h.wait_machine("m1", "the check failing", |m| {
        m.error
            .as_ref()
            .is_some_and(|e| e.message.contains("whoami"))
            && m.conditions
                .iter()
                .any(|c| c.r#type == "Reconciling" && c.status && c.reason == "Retrying")
    })
    .await;
    // Tried again a few times (the backoff is short here), never stopped.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.runtime.observed("m1"), Observed::Running);
    assert_eq!(h.runtime.starts(), starts);
    assert_eq!(
        machine(&h.state().await, "m1").unwrap().phase(),
        Phase::Running
    );

    // Once it answers, the machine is checked and reconciled, still without a restart.
    h.flaky.set_configure_fails(false);
    h.wait_machine("m1", "reconciled", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert_eq!(h.runtime.starts(), starts);
}

#[tokio::test]
async fn a_restart_that_finds_the_machine_seen_as_another_client_stops_it() {
    let (mut h, _kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let starts = h.runtime.starts();
    h.runtime.set_egress_client("m1", "someone-else");
    h.restart().await;
    h.wait_machine("m1", "an error", |m| {
        m.error
            .as_ref()
            .is_some_and(|e| e.message.contains("someone-else"))
    })
    .await;
    // Stopped, then started again by the usual steps (which fail the same way).
    let runtime = h.runtime.clone();
    h.wait_for("a stop and a start", |_| runtime.starts() > starts)
        .await;
}

#[tokio::test]
async fn a_fresh_start_that_cannot_be_checked_is_stopped() {
    let (mut h, _kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.flaky.set_configure_fails(true);
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    let st = h
        .wait_machine("m1", "the check failing", |m| {
            m.error
                .as_ref()
                .is_some_and(|e| e.message.contains("whoami"))
        })
        .await;
    assert_ne!(st.phase(), Phase::Running);
    assert_ne!(h.runtime.observed("m1"), Observed::Running);
}

/// Without a resync to fall back on, PutEgress wakes the machines waiting for it.
#[tokio::test]
async fn put_egress_wakes_the_machines_waiting_for_it() {
    let kanata = Arc::new(FakeKanata::new());
    let mut h = Harness::with_config(towa_node::node::Config {
        resync: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..egress_config(kanata.clone())
    })
    .await;
    h.import("img").await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "waiting for egress", |m| {
        m.conditions.iter().any(|c| c.reason == "EgressPending")
    })
    .await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
}

/// A machine with egress in a crash loop waits out its wait: a PutEgress, which wakes the
/// machines with egress that do not run, does not start it again before.
#[tokio::test]
async fn a_crash_loop_is_not_started_again_at_every_put_egress() {
    let kanata = Arc::new(FakeKanata::new());
    let mut h = Harness::with_config(towa_node::node::Config {
        resync: Duration::from_secs(3600),
        max_backoff: Duration::from_secs(2),
        ..egress_config(kanata.clone())
    })
    .await;
    h.import("img").await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let rt = h.runtime.clone();
    // A first early end is started again at once; the second waits (1 s).
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = rt.starts();
    rt.crash("m1");
    h.wait_for("a restart", |_| rt.starts() > starts).await;
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let starts = rt.starts();
    rt.crash("m1");
    for v in 2..6 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        put_egress(&mut h, config(v, &[("m1", web())])).await;
    }
    assert_eq!(rt.starts(), starts, "not started again by the PutEgress");
    h.wait_for("a restart after the wait", |_| rt.starts() > starts)
        .await;
}

/// An unchanged configuration is not put again while kanata keeps it; a kanata that lost it
/// (restarted) gets it again.
#[tokio::test]
async fn an_unchanged_configuration_is_not_put_again() {
    let (mut h, kanata) = egress_harness().await;
    put_egress(&mut h, config(1, &[("m1", web())])).await;
    h.put(managed("m1", 1, DesiredState::Running))
        .await
        .unwrap();
    h.wait_machine("m1", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let puts = || kanata.state.lock().unwrap().configs.len();
    let before = puts();
    let applied = |v: u64| {
        move |s: &NodeState| {
            s.node
                .as_ref()
                .and_then(|n| n.egress.as_ref())
                .is_some_and(|e| e.applied_version == v && e.error.is_empty())
        }
    };
    // A newer version that assembles the same: applied without a put.
    put_egress(&mut h, config(2, &[("m1", web())])).await;
    h.wait_for("version 2 applied", applied(2)).await;
    assert_eq!(puts(), before);
    // kanata restarted: put again.
    kanata.lose_generation();
    put_egress(&mut h, config(3, &[("m1", web())])).await;
    h.wait_for("version 3 applied", applied(3)).await;
    assert_eq!(puts(), before + 1);
}

/// GetState and PutEgress at once never wait on each other for good (they share the store
/// and the egress's state).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_state_and_put_egress_run_side_by_side() {
    let (h, _kanata) = egress_harness().await;
    let (a, b) = (h.node.clone(), h.node.clone());
    let both = async move {
        let reads = tokio::task::spawn_blocking(move || {
            for _ in 0..500 {
                a.get_state().unwrap();
            }
        });
        let puts = tokio::task::spawn_blocking(move || {
            for v in 1..=500 {
                b.put_egress(config(v, &[("m1", web())])).unwrap();
            }
        });
        reads.await.unwrap();
        puts.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("no deadlock");
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The configuration kanata refuses in these tests: `c` with a mark in its shared part.
fn refused(mut c: EgressConfig) -> EgressConfig {
    let mut shared: serde_json::Value = serde_json::from_str(&c.shared_json).unwrap();
    shared["refuse_me"] = json!(true);
    c.shared_json = shared.to_string();
    c
}

fn refuse_marked(c: &serde_json::Value) -> bool {
    c.get("refuse_me").is_some()
}

fn egress_of(s: &NodeState) -> towa_node_proto::v1::EgressStatus {
    s.node.as_ref().and_then(|n| n.egress.clone()).unwrap()
}

/// kanata refuses the latest configuration: the node falls back to the last one kanata took,
/// without the grants that expired and the machines that went since, so a grant still ends on
/// time and a deletion still finishes. The refusal stays in the status; the fallback is not put
/// again and again; once kanata takes the latest, it is applied.
#[tokio::test]
async fn a_refused_configuration_falls_back_to_the_last_accepted_one_narrowed() {
    let (mut h, kanata) = egress_harness().await;
    let mut m = web();
    m.rulesets = vec![EgressRulesetRef {
        name: "grant-1".into(),
        expires_unix_ms: now_ms() + 5000,
    }];
    m.secrets = [("github.token".to_string(), "cred-1".to_string())].into();
    let v1 = config(1, &[("m1", m), ("m2", web())]);
    put_egress(&mut h, v1.clone()).await;
    for id in ["m1", "m2"] {
        h.put(managed(id, 1, DesiredState::Running)).await.unwrap();
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }
    assert_eq!(kanata.clients()["m1"]["rulesets"], json!(["grant-1"]));

    kanata.state.lock().unwrap().refuse_if = Some(refuse_marked);
    // The refused configuration also takes m1's secret away: the fallback takes it away too.
    let mut v2 = refused(v1.clone());
    v2.machines.get_mut("m1").unwrap().secrets.clear();
    v2.version = 2;
    put_egress(&mut h, v2).await;
    let st = h
        .wait_for("the refusal", |s| !egress_of(s).error.is_empty())
        .await;
    let e = egress_of(&st);
    assert_eq!(e.applied_version, 1, "{e:?}");
    assert!(e.error.contains("refused"), "{e:?}");

    // The grant ends on time though kanata takes nothing newer.
    kanata_until(&kanata, "the grant gone", |k| {
        k.clients()
            .get("m1")
            .is_some_and(|c| c.get("rulesets").is_none())
    })
    .await;
    assert!(kanata.config().unwrap().get("refuse_me").is_none());
    assert!(kanata.clients()["m1"].get("secrets").is_none());

    // A deletion finishes, and its address is let go.
    h.put(managed("m2", 2, DesiredState::Deleted))
        .await
        .unwrap();
    h.wait_machine("m2", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    assert!(!kanata.clients().contains_key("m2"));
    assert!(kanata.clients().contains_key("m1"));

    // Nothing new to fall back to: the fallback is not put again, and the latest is tried
    // after a pause, not in a tight loop.
    let (puts, refusals) = {
        let k = kanata.state.lock().unwrap();
        (k.configs.len(), k.refused)
    };
    tokio::time::sleep(Duration::from_millis(2500)).await;
    {
        let k = kanata.state.lock().unwrap();
        assert_eq!(k.configs.len(), puts, "the fallback was put again");
        assert!(
            // The latest of a version at most once every two seconds.
            k.refused - refusals <= 2,
            "{} refusals",
            k.refused - refusals
        );
    }
    let e = egress_of(&h.state().await);
    assert!(e.error.contains("refused"), "{e:?}");

    // kanata takes it again: the latest is applied.
    kanata.state.lock().unwrap().refuse_if = None;
    h.wait_for("version 2 applied", |s| {
        let e = egress_of(s);
        e.applied_version == 2 && e.error.is_empty()
    })
    .await;
    assert!(kanata.config().unwrap().get("refuse_me").is_some());
}

/// A fallback kanata refuses too is an error, tried again after a pause. After a restart
/// nothing accepted is known: a refusal has nothing to fall back to and kanata keeps what it
/// has.
#[tokio::test]
async fn a_refusal_of_the_fallback_or_without_one_is_an_error() {
    let (mut h, kanata) = egress_harness().await;
    let v1 = config(1, &[("m1", web()), ("m2", web())]);
    put_egress(&mut h, v1.clone()).await;
    for id in ["m1", "m2"] {
        h.put(managed(id, 1, DesiredState::Running)).await.unwrap();
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }

    // Everything refused. The fallback is what kanata has, so it is not put.
    kanata.state.lock().unwrap().refuse_if = Some(|_| true);
    let mut v2 = v1.clone();
    v2.machines.get_mut("m1").unwrap().profile = "other".into();
    v2.version = 2;
    put_egress(&mut h, v2).await;
    h.wait_for("the refusal", |s| egress_of(s).error.contains("keeps"))
        .await;
    // A deletion changes the fallback, which kanata refuses too: the deletion waits.
    h.put(managed("m2", 2, DesiredState::Deleted))
        .await
        .unwrap();
    let st = h
        .wait_for("the fallback refused", |s| {
            egress_of(s).error.contains("failed too")
        })
        .await;
    assert_eq!(egress_of(&st).applied_version, 1);
    assert_ne!(machine(&st, "m2").unwrap().phase(), Phase::Deleted);
    assert!(kanata.clients().contains_key("m2"));
    let refusals = kanata.state.lock().unwrap().refused;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    // At most two puts (the latest and the fallback) every two seconds, however often the
    // detach wakes the applier.
    let more = kanata.state.lock().unwrap().refused - refusals;
    assert!(more <= 4, "{more} refusals");

    // Refused no more: the deletion finishes.
    kanata.state.lock().unwrap().refuse_if = None;
    h.wait_machine("m2", "deleted", |m| m.phase() == Phase::Deleted)
        .await;

    // A restart: nothing accepted is known any more.
    kanata.state.lock().unwrap().refuse_if = Some(refuse_marked);
    let puts = kanata.state.lock().unwrap().configs.len();
    let mut v3 = refused(v1.clone());
    v3.version = 3;
    put_egress(&mut h, v3).await;
    h.restart().await;
    let st = h
        .wait_for("nothing to fall back to", |s| {
            egress_of(s).error.contains("nothing was accepted")
        })
        .await;
    assert_eq!(egress_of(&st).applied_version, 0);
    assert_eq!(kanata.state.lock().unwrap().configs.len(), puts);
    assert_eq!(kanata.clients()["m1"]["profile"], "other");
}
