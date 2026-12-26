//! The member-list rule (ADR-0042): where an object's own `$policy` names a property with `prop:`, no verb
//! changes that property while the value stored or the value written is a list. The data plane is not a verb.

use super::InvokeError;
use crate::policy::Subject;
use crate::store::{Attrs, AttrsExt};
use serde_json::Value;
use std::collections::HashSet;

/// Whether `name`, stored in `row` and written as `written` (`None`: removed), is a member list that `row`'s
/// own `$policy` names. A `$policy` that does not parse counts as naming it.
fn is_member_list(row: &Attrs, name: &str, written: Option<&Value>) -> bool {
    // First, so a write with no list on either side parses no policy.
    if !row.get(name).is_some_and(Value::is_array) && !written.is_some_and(Value::is_array) {
        return false;
    }
    if !row.contains_key("$policy") {
        return false;
    }
    let Some(policy) = row.str_of("$policy").and_then(crate::store::parse_object_policy) else { return true };
    let mut tokens = policy.read.iter().chain(&policy.write).chain(&policy.delete);
    tokens.any(|t| matches!(Subject::parse(t), Subject::Prop(n) if n == name))
}

/// Refuses a verb's write or removal of a member list, `row` being the stored object.
pub(super) fn check(row: &Attrs, name: &str, written: Option<&Value>) -> Result<(), InvokeError> {
    if !is_member_list(row, name, written) {
        return Ok(());
    }
    Err(InvokeError::Forbidden(format!(
        "'{name}' is a member list that the object's `$policy` names; change it with a PUT of the object"
    )))
}

/// Whether a bound commit now meets a member list among the object's `written` names, so that its writes are
/// dropped. Logged.
pub(super) fn drops(object_path: &str, row: &Attrs, written: &HashSet<String>, values: &Attrs) -> bool {
    let Some(name) = written.iter().find(|n| is_member_list(row, n, values.get(*n))) else { return false };
    let name = crate::egress::escape_field(name);
    let object_path_esc = crate::egress::escape_field(object_path);
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "warning: dropped racing writes to '{}' ('{name}' is now a member list its `$policy` names)",
        object_path_esc
    );
    true
}
