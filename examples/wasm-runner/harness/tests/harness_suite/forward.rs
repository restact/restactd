//! Every function of the six verb-tier plugin interfaces reaches the host double through the runner exactly
//! as it does when restactd's engine runs the verb itself: same arguments, same answer, same trace.
//! An error the double raises reaches the inner verb verbatim.
use wasm_runner_harness::bindings::rest_act::plugin::identity::SubjectForm;
use wasm_runner_harness::bindings::rest_act::plugin::object::PropertyValue;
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

/// Every probe command that reaches a function which can fail, with the call it must leave.
const FALLIBLE: [(&str, &str); 21] = [
    ("compose other:verb x", "compose.invoke("),
    ("compose-limited other:verb 5,7 x", "compose.invoke-limited("),
    ("obj-update-at /p k v", "object.update-at("),
    ("obj-update-at-if /p k - - v", "object.update-at-if("),
    ("publish t n d", "event.publish("),
    ("publish-ephemeral t n d", "event.publish-ephemeral("),
    ("obj-set k v", "object.set("),
    ("obj-set-at /p k v", "object.set-at("),
    ("obj-set-at-if /p k - v", "object.set-at-if("),
    ("obj-remove k", "object.remove("),
    ("obj-remove-at /p k", "object.remove-at("),
    ("obj-remove-at-if /p k - -", "object.remove-at-if("),
    ("obj-delete", "object.delete("),
    ("obj-delete-at /p", "object.delete-at("),
    ("obj-remove-bytes", "object.remove-bytes("),
    ("obj-remove-bytes-at /p", "object.remove-bytes-at("),
    ("obj-set-subject k", "object.set-subject("),
    ("obj-set-subject-at /p k", "object.set-subject-at("),
    ("obj-set-bytes text/plain b", "object.set-bytes("),
    ("obj-set-bytes-at /p text/plain b", "object.set-bytes-at("),
    ("llm conn prompt", "llm.complete("),
];

#[test]
fn forwarded_host_compose_event_llm_and_identity_functions() {
    // host.log, compose.invoke, event.publish, llm.complete
    same("log warn héllo wörld ✓", "host.log(", plain);
    same("log info ", "host.log(", plain);
    let r = same("api-root", "host.api-root(", plain);
    assert_eq!(r.ok(), b"/restact/act");

    let comp = || plain().with_compose(|v, i| Ok([v.as_bytes(), b"|", i].concat()));
    let r = same("compose other:verb some input", "compose.invoke(", comp);
    assert_eq!(r.ok(), b"other:verb|some input");
    same("compose other:verb", "compose.invoke(", comp);

    same("publish topic.one name.two {\"k\":\"v ✓\"}", "event.publish(", plain);
    same("publish t n ", "event.publish(", plain);
    same("publish-ephemeral topic.one name.two {\"k\":\"v ✓\"}", "event.publish-ephemeral(", plain);
    same("publish-ephemeral t n ", "event.publish-ephemeral(", plain);

    let r = same("llm conn-a summarise this", "llm.complete(", plain);
    assert!(String::from_utf8_lossy(r.ok()).contains("summarise this"));
    // The forwarded completion carries dropped-content through the runner's pass-through unchanged, both ways.
    let r = same("llm conn-d dropped", "llm.complete(", || Doubles { dropped_content: true, ..plain() });
    assert!(String::from_utf8_lossy(r.ok()).contains("|end|true|"), "dropped-content must reach the guest: {:?}", String::from_utf8_lossy(r.ok()));
    let r = same("llm conn-d whole", "llm.complete(", plain);
    assert!(String::from_utf8_lossy(r.ok()).contains("|end|false|"));
    same("llm-bare conn-c bare request", "llm.complete(", plain);
    same("llm conn-b ünï", "llm.complete(", || Doubles { usd_micros: None, ..plain() });

    // All 9 identity functions (populated and empty/alternate forms).
    let identity_cases: &[(&str, &str, fn() -> Doubles)] = &[
        ("subject", "identity.subject(", plain),
        ("subject", "identity.subject(", || Doubles { subject: None, ..plain() }),
        ("anonymous", "identity.is-anonymous(", plain),
        ("anonymous", "identity.is-anonymous(", || Doubles { subject: None, ..plain() }),
        ("roles", "identity.roles(", plain),
        ("roles", "identity.roles(", || Doubles { roles: vec![], ..plain() }),
        ("scopes", "identity.scopes(", plain),
        ("scopes", "identity.scopes(", || Doubles { scopes: vec![], ..plain() }),
        ("groups", "identity.groups(", plain),
        ("groups", "identity.groups(", || Doubles { groups: vec![], ..plain() }),
        ("claim tenant", "identity.claim(", plain),
        ("claim absent", "identity.claim(", plain),
        ("invoker", "identity.invoker(", plain),
        ("invoker", "identity.invoker(", || Doubles { invoker: None, ..plain() }),
        ("actor", "identity.actor(", plain),
        ("actor", "identity.actor(", || Doubles { actor: None, ..plain() }),
        ("subject-kind", "identity.subject-kind(", plain),
        ("subject-kind", "identity.subject-kind(", || Doubles { subject_kind: SubjectForm::Pairwise, ..plain() }),
    ];
    for &(input, call, d) in identity_cases {
        same(input, call, d);
    }
}

#[test]
fn forwarded_object_interface_functions() {
    same("obj-set-subject title", "object.set-subject(", plain);
    same("obj-set-subject-at /other/obj title", "object.set-subject-at(", plain);
    same("obj-path", "object.path(", plain);
    same("obj-path", "object.path(", || Doubles { self_path: None, ..plain() });

    let with_props = || {
        let mut d = plain();
        d.objects.insert("title".into(), PropertyValue::Text("héllo".into()));
        d.objects.insert("n".into(), PropertyValue::Json("{\"a\":[1,2]}".into()));
        d
    };
    same("obj-get title", "object.get(", with_props);
    same("obj-get n", "object.get(", with_props);
    same("obj-get missing", "object.get(", with_props);
    same("obj-set title a new title ✓", "object.set(", plain);

    let with_other = || {
        let mut d = plain();
        d.objects.insert("/other/obj#title".into(), PropertyValue::Text("there".into()));
        d
    };
    same("obj-get-at /other/obj title", "object.get-at(", with_other);
    same("obj-get-at /other/obj nothing", "object.get-at(", with_other);
    same("obj-set-at /other/obj title v a l", "object.set-at(", plain);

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

    same("obj-remove title", "object.remove(", plain);
    same("obj-remove-at /other/obj title", "object.remove-at(", plain);
    same("obj-delete", "object.delete(", plain);
    same("obj-delete-at /other/obj", "object.delete-at(", plain);
    same("obj-remove-bytes", "object.remove-bytes(", plain);
    same("obj-remove-bytes-at /blob/obj", "object.remove-bytes-at(", plain);

    same("obj-shape", "object.shape(", || {
        let mut d = plain();
        d.objects.insert("a".into(), PropertyValue::Text("1".into()));
        d.objects.insert("b".into(), PropertyValue::Text("2".into()));
        d
    });
    same("obj-shape", "object.shape(", plain);
    same("obj-shape-at /some/where", "object.shape-at(", plain);

    same("obj-get-bytes", "object.get-bytes(", plain);
    same("obj-get-bytes", "object.get-bytes(", || Doubles { blob: None, ..plain() });
    same("obj-get-bytes-at /blob/obj", "object.get-bytes-at(", plain);
    same("obj-get-bytes-at /blob/obj", "object.get-bytes-at(", || Doubles { blob: None, ..plain() });
    same("obj-set-bytes text/plain héllo bytes", "object.set-bytes(", plain);
    same("obj-set-bytes-at /blob/obj text/plain héllo bytes", "object.set-bytes-at(", plain);

    let r = same("obj-query /q/ 10", "object.query(", plain);
    assert!(String::from_utf8_lossy(r.ok()).contains("/q/a"));
    // A limit below the page size, and a cursor handed back in.
    same("obj-query /q/ 1", "object.query(", plain);
    same("obj-query /q/ 5 3 /q/a", "object.query(", plain);
    // No match: an empty page and no cursor.
    same("obj-query /nothing/ 10", "object.query(", plain);
}

#[test]
fn forwarded_limited_compose_keeps_verb_input_and_limits() {
    let comp = || plain().with_compose(|v, i| Ok([v.as_bytes(), b"|", i].concat()));
    let r = same("compose-limited other:verb 5,7 some input", "compose.invoke-limited(", comp);
    assert_eq!(r.ok(), b"other:verb|some input");
    assert_eq!(r.trace.lines(), [r#"compose.invoke-limited("other:verb", "some input", fuel=Some(5), wall-ms=Some(7))"#]);

    // Both extremes, each member alone, and the two shapes the host has to refuse (none, zero).
    for limits in ["18446744073709551615,4294967295", "5,-", "-,7", "-,-", "0,0"] {
        same(&format!("compose-limited other:verb {limits}"), "compose.invoke-limited(", comp);
    }

    let r = same("compose-limited other:verb 5,7", "compose.invoke-limited(", || {
        plain().with_compose(|_, _| Err(("call-limit".into(), "the call passed its fuel limit".into())))
    });
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("call-limit", "the call passed its fuel limit"));
}

#[test]
fn forwarded_update_at_and_update_at_if() {
    use PropertyValue::Text;
    let seeded = || {
        let mut d = plain();
        d.objects.insert("/p#n".into(), Text("old".into()));
        d.objects.insert("/p#rev".into(), PropertyValue::Json("3".into()));
        d
    };
    same("obj-update-at /p n new value", "object.update-at(", seeded);
    let r = same("obj-update-at /p n json:{\"a\":1}", "object.update-at(", seeded);
    assert!(r.trace.lines()[0].ends_with(r#"json:{"a":1})"#), "{:?}", r.trace);
    let r = same("obj-update-at /gone n v", "object.update-at(", seeded);
    assert_eq!(r.err().code, "not-found");

    // Every argument, with expected and compare each given and absent.
    let r = same("obj-update-at-if /p n json:3 rev new value", "object.update-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.update-at-if("/p", "n", text:new value, Some("json:3"), Some("rev"))"#]);
    let r = same("obj-update-at-if /p n old - new", "object.update-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.update-at-if("/p", "n", text:new, Some("text:old"), None)"#]);
    let r = same("obj-update-at-if /p fresh - - json:1", "object.update-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.update-at-if("/p", "fresh", json:1, None, None)"#]);
    let r = same("obj-update-at-if /p n stale - new", "object.update-at-if(", seeded);
    assert_eq!(r.err().code, "precondition-failed");
    let r = same("obj-update-at-if /gone n - - new", "object.update-at-if(", seeded);
    assert_eq!(r.err().code, "not-found");
}

#[test]
fn forwarded_get_many_at() {
    let seeded = || {
        let mut d = plain();
        d.objects.insert("/p#a".into(), PropertyValue::Text("one".into()));
        d.objects.insert("/p#__proto__".into(), PropertyValue::Json("[2]".into()));
        d
    };
    let r = same("obj-get-many-at /p __proto__,gone,a,__proto__", "object.get-many-at(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.get-many-at("/p", ["__proto__", "gone", "a", "__proto__"])"#]);
    assert_eq!(String::from_utf8_lossy(r.ok()), "__proto__=json:[2];a=text:one;__proto__=json:[2]");
    let r = same("obj-get-many-at /p -", "object.get-many-at(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.get-many-at("/p", [])"#]);
    assert_eq!(r.ok(), b"");
}

#[test]
fn forwarded_remove_at_if() {
    let seeded = || {
        let mut d = plain();
        d.objects.insert("/p#n".into(), PropertyValue::Text("old".into()));
        d.objects.insert("/p#rev".into(), PropertyValue::Json("3".into()));
        d
    };
    let r = same("obj-remove-at-if /p n json:3 rev", "object.remove-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.remove-at-if("/p", "n", Some("json:3"), Some("rev"))"#]);
    let r = same("obj-remove-at-if /p n old -", "object.remove-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.remove-at-if("/p", "n", Some("text:old"), None)"#]);
    let r = same("obj-remove-at-if /p fresh - -", "object.remove-at-if(", seeded);
    assert_eq!(r.trace.lines(), [r#"object.remove-at-if("/p", "fresh", None, None)"#]);
    let r = same("obj-remove-at-if /p n stale -", "object.remove-at-if(", seeded);
    assert_eq!(r.err().code, "precondition-failed");
    let r = same("obj-remove-at-if /gone n - -", "object.remove-at-if(", seeded);
    assert_eq!(r.err().code, "not-found");
}

#[test]
fn forwarded_query_select() {
    let rows = || {
        let mut d = plain();
        for (_, properties, _) in &mut d.query_objects {
            properties.push(("title".into(), PropertyValue::Text("t".into())));
            properties.push(("meta".into(), PropertyValue::Json("[1]".into())));
        }
        d
    };
    let r = same("obj-query-select /q/ 5 meta,title 3 /q/a", "object.query-select(", rows);
    assert_eq!(
        r.trace.lines(),
        [r#"object.query-select("/q/", Some("rank"), true, Some(("kind", "doc")), 5, Some(QueryCursor { order-value: "3", path: "/q/a" }), ["meta", "title"])"#]
    );
    assert!(String::from_utf8_lossy(r.ok()).contains("/q/a[title=text:t,meta=json:[1]]"), "{:?}", String::from_utf8_lossy(r.ok()));
    // An empty list is passed on as empty.
    let r = same("obj-query-select /q/ 1 -", "object.query-select(", rows);
    assert!(r.trace.lines()[0].ends_with(", [])"), "{:?}", r.trace);
    assert!(String::from_utf8_lossy(r.ok()).starts_with("/q/a[]@json:3|"), "{:?}", String::from_utf8_lossy(r.ok()));
    same("obj-query-select-bare /q/ 0 title", "object.query-select(", rows);
    same("obj-query-select /nothing/ 10 title", "object.query-select(", rows);
}

#[test]
fn forwarded_fallible_errors_verbatim_runner_codes_and_forgery() {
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

    let long = "x".repeat(20_000);
    for msg in ["", " leading and trailing ", "héllo ✓ 世界 \u{1F600}", "line one\nline two\ttabbed", long.as_str()] {
        let r = same("compose other:verb x", "compose.invoke(", || plain().denying("not-found", msg));
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("not-found", msg));
    }

    // The double raised these codes, so the runner must tell the host's gate they are genuine.
    for (input, call) in FALLIBLE {
        for code in ["cpu-budget", "memory-limit", "trap", "internal"] {
            let r = same(input, call, || plain().denying(code, "from the double"));
            let e = r.err();
            assert_eq!((e.code.as_str(), e.message.as_str()), (code, "from the double"), "{input} / {code}");
        }
    }

    // The compose double succeeds, so nothing handed the verb `cpu-budget`: raising it is a forgery.
    let r = paired("compose-forge other:verb cpu-budget m", plain());
    assert_eq!(r.trace.of("compose.").len(), 1, "the import was reached");
    assert_eq!(r.err().code, "invalid-input");
}
