//! Waiting for a machine to be as declared, inside a tool call, so that the model need not
//! poll get_machine itself.

use std::time::Duration;

use serde_json::Value;

use crate::api::Api;

/// How often the machine is read while waited for.
const POLL: Duration = Duration::from_millis(500);

/// Whether the wait for `m` (towa-api's machine) is over: for the latest declaration, the node
/// reports the declared state, or an error (why it does not get there), or refused the
/// declaration for good. A declaration that has not reached the node (`declaration_error`
/// alone) is sent again: it is waited for.
pub fn settled(m: &Value) -> bool {
    let o = &m["observed"];
    let current = o["generation"].as_i64() >= m["generation"].as_i64();
    let reached = !o["phase"].is_null() && o["phase"] == m["desired_state"];
    m["declaration_rejected"] == Value::Bool(true) || current && (reached || !o["error"].is_null())
}

/// `m` read again until it settles or `wait` passes; the last read. A read that fails or does
/// not answer before `wait` passes ends the wait with the last machine read: the call before it
/// (a create, a change) went through, and its answer is not lost to a later read.
pub async fn machine(api: &Api, token: &str, id: &str, m: Value, wait: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + wait;
    let path = format!("/v1/machines/{id}");
    let mut m = m;
    while !settled(&m) && tokio::time::Instant::now() + POLL <= deadline {
        tokio::time::sleep(POLL).await;
        match tokio::time::timeout_at(deadline, api.get(token, &path)).await {
            Ok(Ok(v)) => m = v,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settled_when_the_node_reports_the_latest_declaration() {
        let m = |phase: &str, observed: i64, error: Value, decl: Value| {
            json!({"desired_state": "running", "generation": 2, "declaration_error": decl,
                   "observed": {"phase": phase, "generation": observed, "error": error}})
        };
        assert!(settled(&m("running", 2, Value::Null, Value::Null)));
        // The phase of an older declaration does not count.
        assert!(!settled(&m("running", 1, Value::Null, Value::Null)));
        assert!(!settled(&m("pending", 0, Value::Null, Value::Null)));
        assert!(!settled(&m("stopped", 2, Value::Null, Value::Null)));
        // Why it will not get there.
        assert!(settled(&m("stopped", 2, json!({"kind": "x"}), Value::Null)));
        assert!(!settled(&m(
            "stopped",
            1,
            json!({"kind": "x"}),
            Value::Null
        )));
        // Not at the node yet: sent again, so waited for.
        assert!(!settled(&m(
            "pending",
            0,
            Value::Null,
            json!({"kind": "x"})
        )));
        // Refused by the node for good: not sent again, so not waited for.
        let mut refused = m("pending", 0, Value::Null, json!({"kind": "x"}));
        refused["declaration_rejected"] = json!(true);
        assert!(settled(&refused));
        assert!(!settled(&json!({"error": "not a machine"})));
    }
}
