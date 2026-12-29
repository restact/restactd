//! A `runs_as=owner` verb of a refused owner runs nothing, host-implemented or not (ADR-0225 D5). Each test holds its
//! set on its own thread, so no other test sees it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::Policy;
use crate::refused_subjects::{hold, Refused};
use crate::store::MemStore;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn a_native_verb_that_runs_as_a_refused_owner_does_not_run() {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("executor");
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let handler: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("sam"));
    spec.runs_as_owner = true;
    exec.register_native_verb("ro/{id}:run", spec, handler);
    let bob = Principal { subject: Some("bob".into()), ..Default::default() };
    let call = || exec.invoke("ro/1:run", Some(VerbKind::Action), &bob, Vec::new());

    {
        let _held = hold(Refused::from_names(["sam".to_string()]));
        let refused = call();
        assert!(
            matches!(&refused, Err(InvokeError::Refused { code, detail })
                if code == "unavailable" && detail == OWNER_REFUSED_DETAIL),
            "{refused:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the handler did not run");
    }
    // A refused caller is judged at sign-in, not here: the switch asks about the owner alone.
    let _held = hold(Refused::from_names(["bob".to_string()]));
    assert_eq!(call().expect("the owner is not refused"), b"done");
}
