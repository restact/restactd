//! Every function of the six verb-tier plugin interfaces reaches the host double through the runner exactly
//! as it does when restactd's engine runs the verb itself: same arguments, same answer, same trace.
//! An error the double raises reaches the inner verb verbatim.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::{Doubles, Pair, Reply};

fn direct(input: &str, d: Doubles) -> Reply {
    Direct::get().run(&fixtures::probe(), input.as_bytes(), FUEL, MEMORY, d)
}

fn paired(input: &str, d: Doubles) -> Reply {
    let env = fixtures::compiled(&fixtures::probe());
    Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), d)
}

/// Run `input` both ways and require the same answer and the same trace. `call` is the trace
/// prefix the function must have left, so two empty traces cannot agree by accident.
fn same(input: &str, call: &str, doubles: impl Fn() -> Doubles) -> Reply {
    let (d, p) = (direct(input, doubles()), paired(input, doubles()));
    assert!(
        d.trace.lines().iter().any(|l| l.starts_with(call)),
        "the direct run of {input:?} left no {call} call: {:?}",
        d.trace
    );
    assert_eq!(p.result, d.result, "answer for {input:?}");
    assert_eq!(p.trace, d.trace, "trace for {input:?}");
    p
}

fn plain() -> Doubles {
    Doubles::default()
}

// The 30 functions the WIT declares, one test each: host 1, compose 1, event 1, llm 1, identity 9,
// object 17.

#[test]
fn host_log() {
    same("log warn héllo wörld ✓", "host.log(", plain);
    same("log info ", "host.log(", plain);
}

#[test]
fn compose_invoke() {
    let d = || plain().with_compose(|v, i| Ok([v.as_bytes(), b"|", i].concat()));
    let r = same("compose other:verb some input", "compose.invoke(", d);
    assert_eq!(r.ok(), b"other:verb|some input");
    same("compose other:verb", "compose.invoke(", d);
}

#[test]
fn event_publish() {
    same("publish topic.one name.two {\"k\":\"v ✓\"}", "event.publish(", plain);
    same("publish t n ", "event.publish(", plain);
}

#[test]
fn llm_complete() {
    let r = same("llm conn-a summarise this", "llm.complete(", plain);
    assert!(String::from_utf8_lossy(r.ok()).contains("summarise this"));
    same("llm-bare conn-c bare request", "llm.complete(", plain);
    same("llm conn-b ünï", "llm.complete(", || Doubles { usd_micros: None, ..plain() });
}

#[test]
fn identity_subject() {
    same("subject", "identity.subject(", plain);
    same("subject", "identity.subject(", || Doubles { subject: None, ..plain() });
}

#[test]
fn identity_is_anonymous() {
    same("anonymous", "identity.is-anonymous(", plain);
    same("anonymous", "identity.is-anonymous(", || Doubles { subject: None, ..plain() });
}

#[test]
fn identity_roles() {
    same("roles", "identity.roles(", plain);
    same("roles", "identity.roles(", || Doubles { roles: vec![], ..plain() });
}

#[test]
fn identity_scopes() {
    same("scopes", "identity.scopes(", plain);
    same("scopes", "identity.scopes(", || Doubles { scopes: vec![], ..plain() });
}

#[test]
fn identity_groups() {
    same("groups", "identity.groups(", plain);
    same("groups", "identity.groups(", || Doubles { groups: vec![], ..plain() });
}

#[test]
fn identity_claim() {
    same("claim tenant", "identity.claim(", plain);
    same("claim absent", "identity.claim(", plain);
}

#[test]
fn identity_invoker() {
    same("invoker", "identity.invoker(", plain);
    same("invoker", "identity.invoker(", || Doubles { invoker: None, ..plain() });
}

#[test]
fn identity_actor() {
    same("actor", "identity.actor(", plain);
    same("actor", "identity.actor(", || Doubles { actor: None, ..plain() });
}

#[test]
fn identity_subject_kind() {
    same("subject-kind", "identity.subject-kind(", plain);
    same("subject-kind", "identity.subject-kind(", || Doubles { subject_kind: wasm_runner_harness::bindings::rest_act::plugin::identity::SubjectForm::Pairwise, ..plain() });
}

#[test]
fn object_set_subject() {
    same("obj-set-subject title", "object.set-subject(", plain);
    same("obj-set-subject-at /other/obj title", "object.set-subject-at(", plain);
}

#[test]
fn object_path() {
    same("obj-path", "object.path(", plain);
    same("obj-path", "object.path(", || Doubles { self_path: None, ..plain() });
}

#[test]
fn object_get() {
    use wasm_runner_harness::bindings::rest_act::plugin::object::PropertyValue;
    let d = || {
        let mut d = plain();
        d.objects.insert("title".into(), PropertyValue::Text("héllo".into()));
        d.objects.insert("n".into(), PropertyValue::Json("{\"a\":[1,2]}".into()));
        d
    };
    same("obj-get title", "object.get(", d);
    same("obj-get n", "object.get(", d);
    same("obj-get missing", "object.get(", d);
}

#[test]
fn object_set() {
    same("obj-set title a new title ✓", "object.set(", plain);
}

#[test]
fn object_get_at() {
    use wasm_runner_harness::bindings::rest_act::plugin::object::PropertyValue;
    let d = || {
        let mut d = plain();
        d.objects.insert("/other/obj#title".into(), PropertyValue::Text("there".into()));
        d
    };
    same("obj-get-at /other/obj title", "object.get-at(", d);
    same("obj-get-at /other/obj nothing", "object.get-at(", d);
}

#[test]
fn object_set_at() {
    same("obj-set-at /other/obj title v a l", "object.set-at(", plain);
}

#[test]
fn object_set_at_if() {
    use wasm_runner_harness::bindings::rest_act::plugin::object::PropertyValue;
    let seeded = || {
        let mut d = plain();
        d.objects.insert("/p#n".into(), PropertyValue::Text("old".into()));
        d
    };
    // Expected matches: the write lands. Expected differs: the double's own conflict comes back.
    same("obj-set-at-if /p n old new", "object.set-at-if(", seeded);
    let r = same("obj-set-at-if /p n stale new", "object.set-at-if(", seeded);
    assert_eq!(r.err().code, "conflict");
    // No expected value: the write succeeds only when the property is absent.
    same("obj-set-at-if /p fresh - first", "object.set-at-if(", plain);
}

#[test]
fn object_remove() {
    same("obj-remove title", "object.remove(", plain);
}

#[test]
fn object_remove_at() {
    same("obj-remove-at /other/obj title", "object.remove-at(", plain);
}

#[test]
fn object_shape() {
    use wasm_runner_harness::bindings::rest_act::plugin::object::PropertyValue;
    same("obj-shape", "object.shape(", || {
        let mut d = plain();
        d.objects.insert("a".into(), PropertyValue::Text("1".into()));
        d.objects.insert("b".into(), PropertyValue::Text("2".into()));
        d
    });
    same("obj-shape", "object.shape(", plain);
}

#[test]
fn object_shape_at() {
    same("obj-shape-at /some/where", "object.shape-at(", plain);
}

#[test]
fn object_get_bytes() {
    same("obj-get-bytes", "object.get-bytes(", plain);
    same("obj-get-bytes", "object.get-bytes(", || Doubles { blob: None, ..plain() });
}

#[test]
fn object_get_bytes_at() {
    same("obj-get-bytes-at /blob/obj", "object.get-bytes-at(", plain);
    same("obj-get-bytes-at /blob/obj", "object.get-bytes-at(", || Doubles { blob: None, ..plain() });
}

#[test]
fn object_set_bytes() {
    same("obj-set-bytes text/plain héllo bytes", "object.set-bytes(", plain);
}

#[test]
fn object_set_bytes_at() {
    same("obj-set-bytes-at /blob/obj text/plain héllo bytes", "object.set-bytes-at(", plain);
}

#[test]
fn object_query() {
    let r = same("obj-query /q/ 10", "object.query(", plain);
    assert!(String::from_utf8_lossy(r.ok()).contains("/q/a"));
    // A limit below the page size, and a cursor handed back in.
    same("obj-query /q/ 1", "object.query(", plain);
    same("obj-query /q/ 5 3 /q/a", "object.query(", plain);
    // No match: an empty page and no cursor.
    same("obj-query /nothing/ 10", "object.query(", plain);
}

// Errors.

/// Every probe command that reaches a function which can fail, with the call it must leave.
const FALLIBLE: [(&str, &str); 12] = [
    ("compose other:verb x", "compose.invoke("),
    ("publish t n d", "event.publish("),
    ("obj-set k v", "object.set("),
    ("obj-set-at /p k v", "object.set-at("),
    ("obj-set-at-if /p k - v", "object.set-at-if("),
    ("obj-remove k", "object.remove("),
    ("obj-remove-at /p k", "object.remove-at("),
    ("obj-set-subject k", "object.set-subject("),
    ("obj-set-subject-at /p k", "object.set-subject-at("),
    ("obj-set-bytes text/plain b", "object.set-bytes("),
    ("obj-set-bytes-at /p text/plain b", "object.set-bytes-at("),
    ("llm conn prompt", "llm.complete("),
];

#[test]
fn a_withheld_capability_reaches_the_inner_verb_verbatim_from_every_fallible_function() {
    for (input, call) in FALLIBLE {
        let d = || plain().denying("forbidden", "capability 'object' is not granted to this verb");
        let r = same(input, call, d);
        let e = r.err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("forbidden", "capability 'object' is not granted to this verb"),
            "{input}"
        );
        assert_eq!(r.trace.lines().len(), 1, "{input}: the denied call is the only one traced");
    }
}

#[test]
fn an_error_message_is_not_trimmed_escaped_or_truncated() {
    let long = "x".repeat(20_000);
    for msg in ["", " leading and trailing ", "héllo ✓ 世界 \u{1F600}", "line one\nline two\ttabbed", long.as_str()] {
        let r = same("compose other:verb x", "compose.invoke(", || plain().denying("not-found", msg));
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("not-found", msg));
    }
}

#[test]
fn a_runner_code_the_double_raised_in_any_forwarded_function_is_honoured_verbatim() {
    // The double raised these codes, so the runner must tell the host's gate they are genuine.
    for (input, call) in FALLIBLE {
        for code in ["cpu-budget", "memory-limit", "trap", "internal"] {
            let r = same(input, call, || plain().denying(code, "from the double"));
            let e = r.err();
            assert_eq!((e.code.as_str(), e.message.as_str()), (code, "from the double"), "{input} / {code}");
        }
    }
}

#[test]
fn a_success_answer_does_not_license_a_forged_runner_code() {
    // The compose double succeeds, so nothing handed the verb `cpu-budget`: raising it is a forgery.
    let r = paired("compose-forge other:verb cpu-budget m", plain());
    assert_eq!(r.trace.of("compose.").len(), 1, "the import was reached");
    assert_eq!(r.err().code, "invalid-input");
}
