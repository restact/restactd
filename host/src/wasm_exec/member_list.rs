//! The member-list rule (ADR-0042): where an object's own `$policy` names a property with `prop:`, no verb
//! changes that property while the value stored or the value written is a list. The data plane is not a verb.

use super::InvokeError;
use crate::policy::Subject;
use crate::store::{Attrs, AttrsExt};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashSet};

/// The properties a row's own `$policy` names with `prop:`.
enum Named {
    These(HashSet<String>),
    /// The `$policy` does not parse, so every property counts as named.
    All,
}

impl Named {
    fn of(row: &Attrs) -> Self {
        if !row.contains_key("$policy") {
            return Named::These(HashSet::new());
        }
        let Some(policy) = row.str_of("$policy").and_then(crate::store::parse_object_policy) else { return Named::All };
        let tokens = policy.read.iter().chain(&policy.write).chain(&policy.delete);
        let named = tokens.filter_map(|t| match Subject::parse(t) {
            Subject::Prop(name) => Some(name),
            _ => None,
        });
        let publish = policy.publish.iter().flat_map(|list| list.named_properties()).map(str::to_string);
        Named::These(named.chain(publish).collect())
    }

    fn holds(&self, name: &str) -> bool {
        match self {
            Named::These(names) => names.contains(name),
            Named::All => true,
        }
    }
}

/// Whether `name` holds a list in `row`, or is `written` as one (`None`: removed).
fn is_list(row: &Attrs, name: &str, written: Option<&Value>) -> bool {
    row.get(name).is_some_and(Value::is_array) || written.is_some_and(Value::is_array)
}

/// Refuses a verb's write or removal of a member list, `row` being the stored object.
pub(super) fn check(row: &Attrs, name: &str, written: Option<&Value>) -> Result<(), InvokeError> {
    judge(row, &OnceCell::new(), name, written)
}

/// [`check`] for every one of `names`; one that `values` does not hold is removed.
pub(super) fn check_all<'a>(
    row: &Attrs,
    names: impl IntoIterator<Item = &'a String>,
    values: &Attrs,
) -> Result<(), InvokeError> {
    let named = OnceCell::new();
    names.into_iter().try_for_each(|name| judge(row, &named, name, values.get(name)))
}

fn judge(row: &Attrs, named: &OnceCell<Named>, name: &str, written: Option<&Value>) -> Result<(), InvokeError> {
    // The list first, so a write with none on either side parses no policy.
    if !is_list(row, name, written) || !named.get_or_init(|| Named::of(row)).holds(name) {
        return Ok(());
    }
    Err(InvokeError::Forbidden(format!(
        "'{name}' is a member list that the object's `$policy` names; change it with a PUT of the object"
    )))
}

/// The names of `written` that are a member list the row's own `$policy` names, stored or as written.
pub(super) fn named_lists<'a>(row: &Attrs, written: &'a HashSet<String>, values: &Attrs) -> BTreeSet<&'a String> {
    let mut lists: BTreeSet<&String> = written.iter().filter(|n| is_list(row, n, values.get(*n))).collect();
    if !lists.is_empty() {
        let named = Named::of(row);
        lists.retain(|n| named.holds(n));
    }
    lists
}

/// Refuses a bound commit that now meets a member list among the object's `written` names. Logged.
pub(super) fn at_commit(
    object_path: &str,
    row: &Attrs,
    written: &HashSet<String>,
    values: &Attrs,
) -> Result<(), InvokeError> {
    let lists = named_lists(row, written, values);
    if lists.is_empty() {
        return Ok(());
    }
    let names = lists.into_iter().map(|n| crate::egress::escape_field(n).to_string()).collect::<Vec<_>>().join(", ");
    let object_path_esc = crate::egress::escape_field(object_path);
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "warning: dropped racing writes to '{}' (now a member list its `$policy` names: {names})",
        object_path_esc
    );
    Err(InvokeError::Forbidden(format!("the object's `$policy` names a member list among: {names}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(policy: Option<Value>, members: Value) -> Attrs {
        let policy = policy.map(|p| ("$policy".to_string(), p));
        policy.into_iter().chain([("members".to_string(), members)]).collect()
    }

    #[test]
    fn many_lists_of_one_record_parse_its_policy_once() {
        let policy = json!({ "read": ["prop:members"] }).to_string();
        let mut lists = row(Some(json!(policy)), json!("bob"));
        lists.extend(["a", "b", "c"].map(|n| (n.to_string(), json!(["x"]))));
        let names: Vec<String> = lists.keys().filter(|n| *n != "$policy").cloned().collect();
        let start = crate::store::policy_parses::count();
        assert!(check_all(&lists, &names, &Attrs::new()).is_ok());
        assert_eq!(crate::store::policy_parses::count() - start, 1);
    }

    #[test]
    fn a_publish_list_names_a_property_as_the_other_lists_do() {
        for (publish, refused) in [
            (json!(["prop:members"]), true),
            (json!(["code:owner", { "code": "owner", "principal": "prop:members" }]), true),
            (json!(["prop:other", "code:owner"]), false),
            (json!([{ "code": "owner", "principal": "sub:members" }]), false),
        ] {
            let policy = json!({ "read": ["public"], "publish": publish }).to_string();
            let list = row(Some(json!(policy)), json!(["bob"]));
            assert_eq!(check(&list, "members", None).is_err(), refused, "{publish}");
        }
    }

    #[test]
    fn a_policy_that_does_not_parse_names_every_property() {
        let named = json!({ "read": ["prop:members"] }).to_string();
        let other = json!({ "read": ["prop:other"] }).to_string();
        for (policy, refused) in [
            (None, false),
            (Some(json!(other)), false),
            (Some(json!(named)), true),
            (Some(json!("{")), true),
            (Some(json!(5)), true),
        ] {
            let at = format!("{policy:?}");
            let list = row(policy.clone(), json!(["bob"]));
            assert_eq!(check(&list, "members", None).is_err(), refused, "{at}: a removal");
            assert_eq!(check(&list, "members", Some(&json!("bob"))).is_err(), refused, "{at}: a name over a list");
            let name = row(policy, json!("bob"));
            assert_eq!(check(&name, "members", Some(&json!(["bob"]))).is_err(), refused, "{at}: a list over a name");
            assert!(check(&name, "members", Some(&json!("eve"))).is_ok(), "{at}: a name over a name");
        }
    }
}
