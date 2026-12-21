//! Tokens: the chain, narrowing, delegation, revocation.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::collections::BTreeSet;

use towa_api::auth::{self, Scope, TokenSpec, authenticate, bootstrap};
use towa_api::db::Db;
use towa_api::error::Kind;

fn scopes(s: &[&str]) -> BTreeSet<Scope> {
    s.iter()
        .map(|s| Scope::parse(s).expect("a scope"))
        .collect()
}

fn set(s: &[&str]) -> BTreeSet<String> {
    s.iter().map(|s| s.to_string()).collect()
}

async fn issue(db: &Db, by: &str, spec: TokenSpec) -> Result<String, towa_api::error::ApiError> {
    let caller = authenticate(db, by).await.unwrap();
    let mut tx = db.begin().await.unwrap();
    let t = auth::issue(&mut tx, &caller, spec).await?;
    tx.commit().await.unwrap();
    Ok(t.token)
}

#[tokio::test]
async fn tokens_narrow_delegate_and_die_with_their_parent() {
    for (name, db, _d) in common::dbs().await {
        let (admin, root) = bootstrap(&db, "admin").await.unwrap();
        let c = authenticate(&db, &root.token).await.unwrap();
        assert!(c.operator && c.has_scope(Scope::Operator), "{name}");
        assert_eq!(c.authority, admin);

        // A wrong secret, a malformed token.
        let last = if root.token.ends_with('x') { "y" } else { "x" };
        let wrong = format!("{}{last}", &root.token[..root.token.len() - 1]);
        assert!(authenticate(&db, &wrong).await.is_err(), "{name}");
        assert!(authenticate(&db, "towa_nonsense").await.is_err(), "{name}");

        // Narrowing: fewer scopes, one project.
        let narrow = issue(
            &db,
            &root.token,
            TokenSpec {
                scopes: scopes(&["machines:read", "tokens:write"]),
                projects: Some(set(&["prj_a"])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let n = authenticate(&db, &narrow).await.unwrap();
        assert_eq!(
            n.scopes,
            scopes(&["machines:read", "tokens:write"]),
            "{name}"
        );
        assert_eq!(n.projects, Some(set(&["prj_a"])));

        // Cannot widen: a scope or a project it does not have.
        let e = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["machines:write"]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.kind, Kind::InvalidSpec, "{name}");
        let e = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                projects: Some(set(&["prj_b"])),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.kind, Kind::InvalidSpec, "{name}");
        // No restriction asked: the parent's stays.
        let inherits = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            authenticate(&db, &inherits).await.unwrap().projects,
            Some(set(&["prj_a"]))
        );

        // Delegation: a service holds the admin's narrowed authority. Any token names a
        // service the holder; only an operator's names anyone else (S28), and a narrowed one is
        // none (S24); asked of a principal that is not there, it answers the same.
        let mut tx = db.begin().await.unwrap();
        let svc = auth::create_principal(&mut tx, "slack-bot", auth::PrincipalKind::Service, false)
            .await
            .unwrap();
        let bob = auth::create_principal(&mut tx, "bob", auth::PrincipalKind::Human, false)
            .await
            .unwrap();
        let agent = auth::create_principal(&mut tx, "helper", auth::PrincipalKind::Agent, false)
            .await
            .unwrap();
        let gone = auth::create_principal(&mut tx, "old-bot", auth::PrincipalKind::Service, false)
            .await
            .unwrap();
        sqlx::query("UPDATE principals SET disabled = 1 WHERE id = $1")
            .bind(&gone)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let to_service = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                holder: Some(svc.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let d = authenticate(&db, &to_service).await.unwrap();
        assert_eq!(d.holder, svc, "{name}");
        for who in [
            bob.as_str(),
            agent.as_str(),
            gone.as_str(),
            "prn_aaaaaaaaaaaaaaaaaaaa",
        ] {
            let e = issue(
                &db,
                &narrow,
                TokenSpec {
                    scopes: scopes(&["machines:read"]),
                    holder: Some(who.to_owned()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert_eq!(e.kind, Kind::PermissionDenied, "{name}: {who}");
        }
        let operator_narrow = issue(
            &db,
            &root.token,
            TokenSpec {
                scopes: scopes(&["machines:read", "tokens:write", "operator"]),
                projects: Some(set(&["prj_a"])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let e = issue(
            &db,
            &operator_narrow,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                holder: Some(bob.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.kind, Kind::PermissionDenied, "{name}");
        let delegated = issue(
            &db,
            &root.token,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                projects: Some(set(&["prj_a"])),
                holder: Some(svc.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let d = authenticate(&db, &delegated).await.unwrap();
        assert_eq!(
            (d.authority.as_str(), d.holder.as_str()),
            (admin.as_str(), svc.as_str()),
            "{name}"
        );

        // Expiry is never later than the parent's.
        let short = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["tokens:write"]),
                expires_ms: Some(towa_api::db::now_ms() + 60_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let shorter = issue(
            &db,
            &short,
            TokenSpec {
                scopes: scopes(&["tokens:write"]),
                expires_ms: Some(towa_api::db::now_ms() + 3_600_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let s = authenticate(&db, &shorter).await.unwrap();
        assert!(
            s.expires_ms.unwrap() <= towa_api::db::now_ms() + 60_000,
            "{name}"
        );
        let expired = issue(
            &db,
            &narrow,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                expires_ms: Some(towa_api::db::now_ms() - 1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            authenticate(&db, &expired).await.is_err(),
            "{name}: an expired token works"
        );

        // A narrowed token cannot revoke its parent; revoking a token ends
        // its whole chain.
        let nc = authenticate(&db, &narrow).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        assert!(
            auth::revoke(&mut tx, &nc, &c.token).await.is_err(),
            "{name}"
        );
        auth::revoke(&mut tx, &nc, &nc.token).await.unwrap();
        tx.commit().await.unwrap();
        for t in [&narrow, &inherits, &short, &shorter] {
            assert!(
                authenticate(&db, t).await.is_err(),
                "{name}: a token outlived its revoked parent"
            );
        }
        assert!(authenticate(&db, &root.token).await.is_ok());

        // A disabled holder's tokens stop working.
        let other = issue(
            &db,
            &root.token,
            TokenSpec {
                scopes: scopes(&["machines:read"]),
                holder: Some(svc.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(authenticate(&db, &other).await.is_ok());
        sqlx::query("UPDATE principals SET disabled = 1 WHERE id = $1")
            .bind(&svc)
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(authenticate(&db, &other).await.is_err(), "{name}");
    }
}

/// A chain with a link that is not there, a cycle, or one longer than 32 tokens is refused, as
/// is a token whose principal is not there; `still_valid` says the same.
#[tokio::test]
async fn broken_chains_are_refused() {
    for (name, db, _d) in common::dbs().await {
        let (admin, root) = bootstrap(&db, "admin").await.unwrap();
        let child = issue(
            &db,
            &root.token,
            TokenSpec {
                scopes: scopes(&["tokens:write"]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let caller = authenticate(&db, &child).await.unwrap();
        assert!(auth::still_valid(&db, &caller).await, "{name}");
        let root_id = authenticate(&db, &root.token).await.unwrap().token;
        let set_parent = |parent: Option<String>| {
            let (db, root_id) = (&db, root_id.clone());
            async move {
                sqlx::query("UPDATE tokens SET parent = $1 WHERE id = $2")
                    .bind(parent)
                    .bind(root_id)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
        };
        // The root's parent is not there.
        set_parent(Some("tok_aaaaaaaaaaaaaaaaaaaa".into())).await;
        assert!(authenticate(&db, &child).await.is_err(), "{name}");
        assert!(!auth::still_valid(&db, &caller).await, "{name}");
        // A cycle: the root's parent is its child.
        set_parent(Some(caller.token.clone())).await;
        assert!(authenticate(&db, &child).await.is_err(), "{name}");
        assert!(authenticate(&db, &root.token).await.is_err(), "{name}");
        set_parent(None).await;
        assert!(authenticate(&db, &child).await.is_ok(), "{name}");
        // 32 tokens in a line pass; 33 do not.
        let mut line = vec![root.token.clone(), child.clone()];
        while line.len() < 33 {
            let next = issue(
                &db,
                line.last().unwrap(),
                TokenSpec {
                    scopes: scopes(&["tokens:write"]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            line.push(next);
        }
        assert!(authenticate(&db, &line[31]).await.is_ok(), "{name}");
        assert!(authenticate(&db, &line[32]).await.is_err(), "{name}");
        // A principal that is not there.
        sqlx::query("UPDATE tokens SET holder = 'prn_aaaaaaaaaaaaaaaaaaaa' WHERE id = $1")
            .bind(&caller.token)
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(authenticate(&db, &child).await.is_err(), "{name}");
        assert!(
            authenticate(&db, &root.token).await.is_ok(),
            "{name}: {admin}"
        );
    }
}
