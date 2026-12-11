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

        // Delegation: a service holds the admin's narrowed authority.
        let mut tx = db.begin().await.unwrap();
        let svc = auth::create_principal(&mut tx, "slack-bot", auth::PrincipalKind::Service, false)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let delegated = issue(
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
        for t in [&narrow, &delegated, &inherits, &short, &shorter] {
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
