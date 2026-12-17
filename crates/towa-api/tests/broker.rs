//! Stage 2a: Credentials whose value towa holds (ADR 6). Their owners register their own
//! values; towa-broker gives a value only to a machine the Credential is bound to now.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use common::stack::*;
use reqwest::Method;
use serde_json::{Value, json};
use towa_api::broker::{Refusal, Resolved, VALUE_FIELD, resolve};

async fn put(api: &TestApi, path: &str, body: Value) -> (u16, Value) {
    api.call(&api.token, Method::PUT, path, None, Some(body))
        .await
}

async fn value_for(api: &TestApi, cred: &str, machine: &str) -> Result<String, Refusal> {
    match resolve(&api.db, &test_broker(), cred, machine)
        .await
        .unwrap()
    {
        Resolved::Value { fields: f, .. } => Ok(String::from_utf8(f[VALUE_FIELD].clone()).unwrap()),
        Resolved::Refused(r) => Err(r),
    }
}

#[tokio::test]
async fn owners_register_their_values_and_only_bound_machines_get_them() {
    for (name, db, _d) in common::dbs().await {
        let node = TestNode::with_egress().await;
        let kanata = node.kanata.clone().unwrap();
        let api = TestApi::start(db).await;
        let s = api.setup(&node).await;

        for (path, body) in [
            (
                format!("/v1/egress/secret-sources/{BROKER_SOURCE}"),
                json!({"type": "grpc", "endpoint": "unix:/run/towa-broker.sock"}),
            ),
            (
                "/v1/egress/rulesets/web".into(),
                json!({
                    "slots": {"token": {"placeholder": "tok_{id}", "hints": {"env": ["TOKEN"]}}},
                    "allow": [{"hosts": ["example.com"]}],
                    "inject": [{"slot": "token", "hosts": ["api.example.com"], "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/rulesets/oauth".into(),
                json!({
                    "slots": {"session": {"fields": {"access_token": "at_{id}", "refresh_token": "rt_{id}"}}},
                    "inject": [{"slot": "session", "field": "access_token", "hosts": ["api.example.com"],
                                "header": "authorization"}],
                }),
            ),
            (
                "/v1/egress/profiles/web".into(),
                json!({"rulesets": ["web"]}),
            ),
        ] {
            let (st, v) = put(&api, &path, body).await;
            assert_eq!(st, 200, "{name}: {path}: {v}");
        }
        let (st, _) = api
            .call(
                &api.token,
                Method::PATCH,
                &format!("/v1/projects/{}", s.project),
                None,
                Some(json!({"default_profile": "web"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        api.post(
            &format!("/v1/projects/{}/templates", s.project),
            "template-net",
            json!({"name": "net", "image": "base", "runtime_class": CLASS, "network": "egress",
                   "resources": {"vcpus": 1, "memory_bytes": 256 * MIB, "disk_bytes": 1024 * MIB}}),
        )
        .await;

        // alice, a member and no operator.
        let (_, alice) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/principals",
                None,
                Some(json!({"name": "alice"})),
            )
            .await;
        let alice_id = alice["principal"]["id"].as_str().unwrap().to_owned();
        let alice_token = alice["token"]["token"].as_str().unwrap().to_owned();
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{}/members/{alice_id}", s.project),
                None,
                Some(json!({"role": "member"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        let alice_call = |key: &'static str, body: Value| {
            let (api, t) = (&api, alice_token.clone());
            async move {
                api.call(&t, Method::POST, "/v1/credentials", Some(key), Some(body))
                    .await
            }
        };

        // Her own value, for her own Credential.
        let (st, cred) = alice_call(
            "c1",
            json!({"slot": "web.token", "value": "alice-secret", "description": "gh"}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {cred}");
        let cred_id = cred["id"].as_str().unwrap().to_owned();
        assert_eq!(cred["owner"], alice_id.as_str(), "{name}");
        assert_eq!(cred["source"], BROKER_SOURCE, "{name}");
        assert_eq!(cred["ref"], cred_id.as_str(), "{name}");
        assert!(
            !cred.to_string().contains("alice-secret"),
            "{name}: the value came back: {cred}"
        );
        let sealed: String =
            sqlx::query_scalar("SELECT sealed FROM credential_values WHERE credential = $1")
                .bind(&cred_id)
                .fetch_one(&api.db.pool)
                .await
                .unwrap();
        assert!(!sealed.contains("alice-secret"), "{name}: stored as is");
        // The same key again: the first answer, and no second Credential.
        let (st, again) = alice_call(
            "c1",
            json!({"slot": "web.token", "value": "alice-secret", "description": "gh"}),
        )
        .await;
        assert_eq!((st, &again["id"]), (201, &cred["id"]), "{name}");
        let (st, v) = alice_call(
            "c1",
            json!({"slot": "web.token", "value": "other", "description": "gh"}),
        )
        .await;
        assert_eq!(st, 409, "{name}: another value under the same key: {v}");

        // What she may not do.
        for (key, body, want) in [
            (
                "c2",
                json!({"slot": "web.token", "fields": {"value": "x"}}),
                400,
            ),
            ("c3", json!({"slot": "oauth.session", "value": "x"}), 400),
            (
                "c4",
                json!({"slot": "oauth.session", "fields": {"access_token": "x"}}),
                400,
            ),
            (
                "c5",
                json!({"slot": "web.token", "value": "x", "source": "towa", "ref": "crd_x"}),
                400,
            ),
            (
                "c11",
                json!({"slot": "web.token", "value": "x", "owner": "nobody-at-all"}),
                403,
            ),
            ("c12", json!({"slot": "web.token", "value": ""}), 400),
            (
                "c6",
                json!({"slot": "web.token", "value": "x", "owner": "admin"}),
                403,
            ),
            (
                "c7",
                json!({"slot": "web.token", "value": "x", "project": s.project}),
                404,
            ),
            ("c8", json!({"slot": "web.nope", "value": "x"}), 400),
            (
                "c9",
                json!({"slot": "web.token", "value": "x".repeat(70 * 1024)}),
                400,
            ),
        ] {
            let (st, v) = alice_call(key, body.clone()).await;
            assert_eq!(st, want, "{name}: {body}: {v}");
        }
        // A slot with fields takes exactly those.
        let (st, v) = alice_call(
            "c10",
            json!({"slot": "oauth.session", "fields": {"access_token": "a", "refresh_token": "r"}}),
        )
        .await;
        assert_eq!(st, 201, "{name}: {v}");
        let session_id = v["id"].as_str().unwrap().to_owned();
        // An operator does not point a ref of towa-broker's source anywhere.
        let (st, v) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/credentials",
                Some("op-1"),
                Some(json!({"owner": alice_id, "source": BROKER_SOURCE, "ref": cred_id, "slot": "web.token"})),
            )
            .await;
        assert_eq!(st, 400, "{name}: {v}");

        // Her machine with it, and another without.
        let machine = |key: &'static str, body: Value| {
            let (api, t, p) = (&api, alice_token.clone(), s.project.clone());
            async move {
                let (st, v) = api
                    .call(
                        &t,
                        Method::POST,
                        &format!("/v1/projects/{p}/machines"),
                        Some(key),
                        Some(body),
                    )
                    .await;
                assert_eq!(st, 201, "{v}");
                v["id"].as_str().unwrap().to_owned()
            }
        };
        let with = machine(
            "m1",
            json!({"name": "with", "template": "net", "egress": {"credentials": {"web.token": cred_id}}}),
        )
        .await;
        let without = machine("m2", json!({"name": "without", "template": "net"})).await;
        api.wait("running", &format!("/v1/machines/{with}"), |m| {
            observed(m, "running", 1)
        })
        .await;
        assert_eq!(
            kanata.config().unwrap()["secrets"][&cred_id],
            json!({"source": BROKER_SOURCE, "ref": cred_id}),
            "{name}: kanata asks towa-broker for it by its ID"
        );

        assert_eq!(
            value_for(&api, &cred_id, &with).await,
            Ok("alice-secret".into()),
            "{name}"
        );
        assert_eq!(
            value_for(&api, &cred_id, &without).await,
            Err(Refusal::NotBound),
            "{name}"
        );
        assert_eq!(
            value_for(&api, &cred_id, "mch_nope").await,
            Err(Refusal::NoSuchMachine),
            "{name}"
        );
        assert_eq!(
            value_for(&api, "crd_nope", &with).await,
            Err(Refusal::NoSuchCredential),
            "{name}"
        );

        // Out of the project: her personal Credential is no longer usable there.
        let (st, _) = api
            .call(
                &api.token,
                Method::DELETE,
                &format!("/v1/projects/{}/members/{alice_id}", s.project),
                None,
                None,
            )
            .await;
        assert!(st == 200 || st == 204, "{name}: {st}");
        assert_eq!(
            value_for(&api, &cred_id, &with).await,
            Err(Refusal::NotUsable),
            "{name}"
        );
        let (st, _) = api
            .call(
                &api.token,
                Method::PUT,
                &format!("/v1/projects/{}/members/{alice_id}", s.project),
                None,
                Some(json!({"role": "member"})),
            )
            .await;
        assert_eq!(st, 200, "{name}");
        // The binding stayed in the machine's field: back in the project, she uses it again
        // (docs/design/egress.md, what stage 1e leaves).
        assert_eq!(
            value_for(&api, &cred_id, &with).await,
            Ok("alice-secret".into()),
            "{name}"
        );

        // Revoked: the value is gone with it.
        let (st, _) = api
            .call(
                &alice_token,
                Method::DELETE,
                &format!("/v1/credentials/{cred_id}"),
                None,
                None,
            )
            .await;
        assert_eq!(st, 204, "{name}");
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM credential_values WHERE credential = $1")
                .bind(&cred_id)
                .fetch_one(&api.db.pool)
                .await
                .unwrap();
        assert_eq!(left, 0, "{name}");
        assert_eq!(
            value_for(&api, &cred_id, &with).await,
            Err(Refusal::NotBound),
            "{name}: the binding went with it"
        );

        // A slot with fields: only those the inject rules write leave towa-broker. The project
        // lets its members add the ruleset (S47).
        api.patch(
            &format!("/v1/projects/{}", s.project),
            json!({"allowed_rulesets": ["oauth"]}),
        )
        .await;
        let (st, v) = api
            .call(
                &alice_token,
                Method::POST,
                &format!("/v1/projects/{}/machines", s.project),
                Some("m3"),
                Some(json!({"name": "oauth", "template": "net",
                            "egress": {"rulesets": ["oauth"], "credentials": {"oauth.session": session_id}}})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {v}");
        let oauth = v["id"].as_str().unwrap().to_owned();
        match resolve(&api.db, &test_broker(), &session_id, &oauth)
            .await
            .unwrap()
        {
            Resolved::Value { fields: f, .. } => assert_eq!(
                f.keys().collect::<Vec<_>>(),
                ["access_token"],
                "{name}: the refresh token left towa-broker"
            ),
            Resolved::Refused(r) => panic!("{name}: {r:?}"),
        }
        // Opened with another key: unreadable, not given.
        let other = towa_api::broker::Broker {
            source: BROKER_SOURCE.into(),
            vault: towa_api::vault::Vault::from_keys(&[[9; towa_api::vault::KEY_LEN]]).unwrap(),
            machine_token_slot: None,
        };
        assert!(
            matches!(
                resolve(&api.db, &other, &session_id, &oauth).await.unwrap(),
                Resolved::Refused(Refusal::Unreadable)
            ),
            "{name}"
        );

        // Shared with the project by an operator for carol: any machine of the project may
        // use it, until carol is disabled.
        let (_, carol) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/principals",
                None,
                Some(json!({"name": "carol"})),
            )
            .await;
        let carol_id = carol["principal"]["id"].as_str().unwrap().to_owned();
        let (st, shared) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/credentials",
                Some("shared-1"),
                Some(
                    json!({"slot": "web.token", "value": "team-secret", "owner": carol_id,
                            "project": s.project}),
                ),
            )
            .await;
        assert_eq!(st, 201, "{name}: {shared}");
        let shared_id = shared["id"].as_str().unwrap().to_owned();
        let (st, v) = api
            .call(
                &alice_token,
                Method::PUT,
                &format!("/v1/machines/{with}/egress"),
                None,
                Some(json!({"profile": "web", "credentials": {"web.token": shared_id}})),
            )
            .await;
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(
            value_for(&api, &shared_id, &with).await,
            Ok("team-secret".into()),
            "{name}"
        );
        sqlx::query("UPDATE principals SET disabled = 1 WHERE id = $1")
            .bind(&carol_id)
            .execute(&api.db.pool)
            .await
            .unwrap();
        assert_eq!(
            value_for(&api, &shared_id, &with).await,
            Err(Refusal::NotUsable),
            "{name}"
        );

        // A Credential whose value is elsewhere is not towa-broker's to give.
        put(
            &api,
            "/v1/egress/secret-sources/env",
            json!({"type": "env"}),
        )
        .await;
        let (st, env) = api
            .call(
                &api.token,
                Method::POST,
                "/v1/credentials",
                Some("env-1"),
                Some(json!({"owner": alice_id, "source": "env", "ref": "KANATA_SECRET_X", "slot": "web.token"})),
            )
            .await;
        assert_eq!(st, 201, "{name}: {env}");
        assert_eq!(
            value_for(&api, env["id"].as_str().unwrap(), &with).await,
            Err(Refusal::NotHeldHere),
            "{name}"
        );

        // No value in an event or an idempotency record.
        for (table, cols) in [
            ("events", "data"),
            ("idempotency", "request_hash || response"),
        ] {
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {table} WHERE {cols} LIKE '%alice-secret%' OR {cols} LIKE '%team-secret%'"
            )))
            .fetch_one(&api.db.pool)
            .await
            .unwrap();
            assert_eq!(n, 0, "{name}: a value in {table}");
        }
    }
}
