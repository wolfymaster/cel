use std::collections::BTreeMap;

use schemars::schema_for;
use serde_json::Value;

use crate::manifest::Manifest;
use crate::ops::Op;
use crate::rules::RuleDef;
use crate::schema::{Edge, Node};
use crate::statechart::Statechart;

/// JSON Schemas of the on-disk files and of the op batch agents send, keyed `manifest`, `node`,
/// `edge`, `machine`, `rule` and `ops` (an array of ops). Derived from the Rust types, so they cannot
/// drift from what the loader accepts structurally; semantic rules (unique names, parent
/// references) are enforced by the loader, not by these schemas.
pub fn format_schemas() -> BTreeMap<&'static str, Value> {
    BTreeMap::from([
        ("manifest", Value::from(schema_for!(Manifest))),
        ("node", Value::from(schema_for!(Node))),
        ("edge", Value::from(schema_for!(Edge))),
        ("machine", Value::from(schema_for!(Statechart))),
        ("rule", Value::from(schema_for!(RuleDef))),
        ("ops", Value::from(schema_for!(Vec<Op>))),
    ])
}
