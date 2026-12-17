//! Egress resources (docs/design/egress.md, "API の資源"): kanata's secret sources, rulesets
//! and profiles (an operator's), Credentials, a machine's egress field and grants.
//!
//! Every change that alters an assembled configuration bumps the egress version first, checks
//! the whole result with kanata's library, and only then writes (crate::egress).

use axum::Router;
use axum::routing::{delete, get, post, put};

use super::AppState;

mod credentials;
mod grants;
mod machine;
mod resources;

pub use credentials::MAX_CREDENTIALS_PER_OWNER;
use credentials::{create_credential, list_credentials, revoke_credential, show_credential};
use grants::{create_grant, revoke_grant};
use machine::{put_machine_egress, show_machine_egress};
use resources::{delete_resource, list_resources, put_resource, show_resource};

/// Takes the egress version's row without changing the version: for a transaction that changes
/// nothing assembled but must queue with the writers that do (one that deletes what it names,
/// say), in the order every writer takes (the version first).
pub(crate) async fn hold_version(tx: &mut crate::db::Tx<'_>) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE counters SET n = n WHERE id = $1")
        .bind(EGRESS_COUNTER)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The egress version's row in `counters` (crate::egress::bump).
const EGRESS_COUNTER: &str = "egress";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/egress/{kind}", get(list_resources))
        .route(
            "/v1/egress/{kind}/{name}",
            put(put_resource).get(show_resource).delete(delete_resource),
        )
        .route(
            "/v1/credentials",
            post(create_credential).get(list_credentials),
        )
        .route(
            "/v1/credentials/{id}",
            get(show_credential).delete(revoke_credential),
        )
        .route(
            "/v1/machines/{id}/egress",
            get(show_machine_egress).put(put_machine_egress),
        )
        .route("/v1/machines/{id}/egress/grants", post(create_grant))
        .route("/v1/grants/{id}", delete(revoke_grant))
}
