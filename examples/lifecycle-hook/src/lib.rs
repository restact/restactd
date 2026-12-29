//! `lifecycle-hook` — a test/diagnostic lifecycle-hook verb (ADR-0035). The host
//! invokes a verb named `onCreate`/`onChange`/`onDelete` on the bound object after
//! a data-plane mutation, passing a small JSON event payload
//! (`{"event","object","subject"}`) as the input. This hook records that payload on
//! a SEPARATE `hooklog` object (via the `object` capability's `set-at`, ADR-0033),
//! so a test can observe that the hook fired and for which event — without writing
//! back to the object being mutated (which would be circular for `onDelete`).
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::object;
use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let event = String::from_utf8(input)
            .map_err(|_| InvocationError { code: "invalid-input".into(), message: "not UTF-8".into() })?;
        // Record the event payload on the shared `hooklog` object so the firing is
        // observable. The hook runs under registrant authority (the hook verb's
        // owner), so `set-at` can only write where that OWNER could — never the
        // triggering caller; the hook is never a confused deputy.
        object::set_at("hooklog", "last", &object::PropertyValue::Text(event))
            .map_err(|e| InvocationError { code: e.code, message: e.message })?;
        Ok(b"ok".to_vec())
    }
}

bindings::export!(Component with_types_in bindings);
