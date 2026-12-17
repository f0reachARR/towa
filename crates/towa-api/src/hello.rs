//! A node's Hello as towa-api keeps it (`nodes.hello`, JSON): what the node and each of its
//! runtime classes say they can do (the capabilities of towa_node_proto::capability).

use serde_json::Value;
use towa_node_proto::capability;

/// A node's Hello, read once; one that is not there or cannot be read says nothing.
#[derive(Clone, Debug, Default)]
pub struct Hello(Value);

impl Hello {
    /// From the column's text (None: the node has not reported yet).
    pub fn parse(text: Option<&str>) -> Hello {
        Hello(
            text.and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or(Value::Null),
        )
    }

    pub fn from_value(v: Value) -> Hello {
        Hello(v)
    }

    pub fn value(&self) -> &Value {
        &self.0
    }

    /// Whether the node reports `cap`.
    pub fn has_cap(&self, cap: &str) -> bool {
        self.0["capabilities"]
            .as_array()
            .is_some_and(|a| a.iter().any(|c| c == cap))
    }

    fn class(&self, class: &str) -> Option<&Value> {
        self.0["runtime_classes"]
            .as_array()?
            .iter()
            .find(|c| c["name"] == class)
    }

    /// Whether the node offers the runtime class.
    pub fn has_class(&self, class: &str) -> bool {
        self.class(class).is_some()
    }

    /// Whether the node's runtime class reports `cap`.
    pub fn class_has(&self, class: &str, cap: &str) -> bool {
        self.class(class).is_some_and(|c| {
            c["capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|x| x == cap))
        })
    }

    /// Whether the node has kanata and the class takes machines with egress.
    pub fn has_egress(&self, class: &str) -> bool {
        self.has_cap(capability::EGRESS) && self.class_has(class, capability::CLASS_EGRESS_MANAGED)
    }

    /// Whether the class suspends machines.
    pub fn suspends(&self, class: &str) -> bool {
        self.class_has(class, capability::CLASS_SUSPEND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hello_says_what_it_says() {
        let h = Hello::from_value(json!({
            "capabilities": [capability::EGRESS],
            "runtime_classes": [
                {"name": "fc", "capabilities": [capability::CLASS_SUSPEND, capability::CLASS_EGRESS_MANAGED]},
                {"name": "gv", "capabilities": []},
            ],
        }));
        assert!(h.has_cap(capability::EGRESS));
        assert!(h.has_class("gv") && !h.has_class("x"));
        assert!(h.suspends("fc") && !h.suspends("gv") && !h.suspends("x"));
        assert!(h.has_egress("fc") && !h.has_egress("gv"));
        let none = Hello::parse(None);
        assert!(!none.has_class("fc") && !none.has_cap(capability::EGRESS));
        assert!(!Hello::parse(Some("not json")).has_class("fc"));
    }
}
