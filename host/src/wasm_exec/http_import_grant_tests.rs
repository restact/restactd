//! Deploy grants a component the `request` and `response` imports exactly while the host
//! advertises `verb-http-handler`, and refuses them by name otherwise (ADR-0161 D2, D6).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::{gated_probe_bytes, probe_bytes, query_probe_bytes};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use crate::http_verb::{HttpDecl, TOKEN_HANDLERS};
use crate::policy::Policy;
use crate::store::MemStore;
use crate::wasm_exec::{DeployError, DeployOptions, Limits, VerbKind, WasmtimeExecutor};

fn opts(http: Option<HttpDecl>) -> DeployOptions {
    DeployOptions {
        http,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

fn exec(advertised: &[&str]) -> WasmtimeExecutor {
    let e = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    e.set_advertised_features(Arc::new(advertised.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()));
    e
}

#[test]
fn the_http_imports_are_refused_by_name_while_the_token_is_not_advertised() {
    let bytes = probe_bytes();
    for advertised in [&[][..], &["composition"][..]] {
        let e = exec(advertised);
        match e.prepare_deploy("o:v", &bytes, true, &opts(None)) {
            Err(DeployError::DisallowedImport(i)) => {
                assert!(i.starts_with("rest-act:plugin/request") || i.starts_with("rest-act:plugin/response"), "{i}")
            }
            Err(other) => panic!("wanted disallowed-import, got {other:?}"),
            Ok(_) => panic!("the HTTP imports were granted without the token"),
        }
    }
}

#[test]
fn the_http_imports_are_granted_while_the_token_is_advertised() {
    let e = exec(&[TOKEN_HANDLERS, "composition"]);
    let r = e.prepare_deploy("o:v", &probe_bytes(), true, &opts(Some(HttpDecl::default())));
    assert!(r.is_ok(), "the probe deploys with the token advertised: {:?}", r.err());
}

/// A name that only starts like `request` or `response` is an unknown interface, whatever the HTTP-handler settings.
#[test]
fn a_longer_name_is_refused_as_an_unknown_interface() {
    let cells = [(&[][..], None), (&[TOKEN_HANDLERS][..], None), (&[TOKEN_HANDLERS][..], Some(HttpDecl::default()))];
    for name in ["rest-act:plugin/requests@0.1.0", "rest-act:plugin/responsex"] {
        let bytes = crate::tests::link_at_deploy_tests::verb_component(&format!(r#"(import "{name}" (instance))"#));
        for (advertised, http) in cells.clone() {
            match exec(advertised).prepare_deploy("o:v", &bytes, true, &opts(http)) {
                Err(DeployError::DisallowedImport(i)) => assert_eq!(i, name),
                Err(other) => panic!("{name}: wanted disallowed-import, got {other:?}"),
                Ok(_) => panic!("{name} deployed"),
            }
        }
    }
}

/// A name that only starts like a gated capability is an unknown interface too: no rule of the capability it
/// resembles answers for it, for either kind, with or without the llm connector.
#[test]
fn a_capability_look_alike_is_refused_as_an_unknown_interface() {
    let egress = || match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected egress to configure, got {other:?}"),
    };
    let mut wrong = Vec::new();
    for short in ["composex", "objects", "object-store", "events", "llms"] {
        for version in ["", "@0.1.0"] {
            let name = format!("rest-act:plugin/{short}{version}");
            let bytes = crate::tests::link_at_deploy_tests::verb_component(&format!(r#"(import "{name}" (instance))"#));
            for connector in [false, true] {
                for kind in [VerbKind::Action, VerbKind::Function] {
                    let mut e = exec(&["composition"]);
                    if connector {
                        e.set_egress_config(egress());
                    }
                    let mut o = opts(None);
                    o.kind = kind;
                    let got = match e.prepare_deploy("o:v", &bytes, true, &o) {
                        Err(DeployError::DisallowedImport(i)) if i == name => continue,
                        Err(other) => format!("{other:?}"),
                        Ok(_) => "deployed".to_string(),
                    };
                    wrong.push(format!("{name} {kind:?} connector={connector}: {got}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wanted disallowed-import naming the import:\n{}", wrong.join("\n"));
}

/// The types of the `object` and `compose` interfaces that the gate fixture's functions use, as an instance type body.
const CONTRACT_TYPES: &str = r#"
  (type $e0 (record (field "code" string) (field "message" string)))
  (export "invocation-error" (type $error (eq $e0)))
  (type $v0 (variant (case "text" string) (case "json" string)))
  (export "property-value" (type $value (eq $v0)))
  (type $c0 (record (field "order-value" string) (field "path" string)))
  (export "query-cursor" (type $cursor (eq $c0)))
  (type $o0 (record (field "path" string) (field "properties" (list (tuple string $value))) (field "order-value" $value)))
  (export "query-object" (type $object (eq $o0)))
  (type $p0 (record (field "objects" (list $object)) (field "cursor" (option $cursor))))
  (export "query-page" (type $page (eq $p0)))
  (type $l0 (record (field "fuel" (option u64)) (field "wall-ms" (option u32))))
  (export "call-limits" (type $limits (eq $l0)))
"#;

/// A contract function whose feature token this host does not advertise is refused at upload by its name, although the
/// linker provides it for the script runners. The imports have their contract types, so the linker accepts them and
/// only the gate can refuse; the first three cases show that the fixture's types link.
#[test]
fn a_function_behind_an_unadvertised_token_is_refused_by_name() {
    let set_at = r#"(param "path" string) (param "name" string) (param "value" $value)"#;
    let query = r#"(param "prefix" string) (param "order-by" (option string)) (param "descending" bool)
      (param "predicate" (option (tuple string string))) (param "limit" u32) (param "cursor" (option $cursor))"#;
    let invoke = r#"(param "verb" string) (param "input" (list u8))"#;
    let written = "(result (result (error $error)))";
    let answered = "(result (result (list u8) (error $error)))";
    let cases = [
        ("object", "set-at", format!("{set_at} {written}"), true),
        ("object", "query", format!("{query} (result $page)"), true),
        ("compose", "invoke", format!("{invoke} {answered}"), true),
        ("object", "update-at", format!("{set_at} {written}"), true),
        (
            "object",
            "update-at-if",
            format!(r#"{set_at} (param "expected" (option $value)) (param "compare" (option string)) {written}"#),
            true,
        ),
        ("object", "query-select", format!(r#"{query} (param "properties" (list string)) (result $page)"#), false),
        ("compose", "invoke-limited", format!(r#"{invoke} (param "limits" $limits) {answered}"#), true),
    ];
    for (interface, function, signature, provided) in cases {
        let name = format!("rest-act:plugin/{interface}@0.1.0");
        let import =
            format!(r#"(import "{name}" (instance {CONTRACT_TYPES} (export "{function}" (func {signature}))))"#);
        let bytes = crate::tests::link_at_deploy_tests::verb_component(&import);
        match (exec(&["composition"]).prepare_deploy("o:v", &bytes, true, &opts(None)), provided) {
            (Ok(_), true) => {}
            (Err(DeployError::DisallowedImport(i)), false) => {
                assert_eq!(i, format!("{name} (function '{function}')"));
            }
            (Err(other), _) => panic!("{function}: provided={provided}, got {other:?}"),
            (Ok(_), false) => panic!("{function}: granted without its token"),
        }
    }
}

#[test]
fn a_component_importing_the_http_interfaces_needs_the_declaration() {
    let e = exec(&[TOKEN_HANDLERS, "composition"]);
    match e.prepare_deploy("o:v", &probe_bytes(), true, &opts(None)) {
        Err(DeployError::InvalidInput(d)) => assert!(d.contains("http"), "{d}"),
        Err(other) => panic!("wanted invalid-input, got {other:?}"),
        Ok(_) => panic!("an undeclared HTTP verb deployed"),
    }
}

/// The compile runs before the verb's lock, so the declaration it was checked against can be gone at the commit.
#[test]
fn a_declaration_gone_by_the_commit_refuses_the_http_imports() {
    let e = exec(&[TOKEN_HANDLERS, "composition"]);
    let bytes =
        crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/request@0.1.0" (instance))"#);
    let prepare = || match e.prepare_deploy("o:v", &bytes, true, &opts(Some(HttpDecl::default()))) {
        Ok(p) => p,
        Err(err) => panic!("the component prepares with the declaration: {err:?}"),
    };
    match e.commit_deploy("o:v", &bytes, prepare(), opts(None)) {
        Err(DeployError::InvalidInput(d)) => assert!(d.contains("without the http parameter"), "{d}"),
        Err(other) => panic!("wanted invalid-input, got {other:?}"),
        Ok(_) => panic!("an undeclared HTTP verb deployed"),
    }
    let kept = e.commit_deploy("o:v", &bytes, prepare(), opts(Some(HttpDecl::default())));
    assert!(kept.is_ok(), "control: {:?}", kept.err());
}

/// The `rest-act:plugin` interfaces a component imports, each with the functions it imports from it
/// (the component type carries only the functions the guest uses, so a gated function shows here).
fn plugin_imports(bytes: &[u8]) -> BTreeMap<String, BTreeSet<String>> {
    use wasmtime::component::types::ComponentItem;
    let e = exec(&[TOKEN_HANDLERS]);
    let (component, _, _) = e.compile_code(bytes).expect("the fixture compiles");
    let engine = component.engine();
    let mut out = BTreeMap::new();
    for (name, item) in component.component_type().imports(engine) {
        let Some(iface) = name.strip_prefix("rest-act:plugin/") else { continue };
        let iface = iface.split('@').next().unwrap_or(iface).to_string();
        let funcs = match item.ty {
            ComponentItem::ComponentInstance(i) => i
                .exports(engine)
                .filter(|(_, it)| matches!(it.ty, ComponentItem::ComponentFunc(_)))
                .map(|(n, _)| n.to_string())
                .collect(),
            _ => BTreeSet::new(),
        };
        out.insert(iface, funcs);
    }
    out
}

fn want(spec: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
    spec.iter().map(|(i, fs)| (i.to_string(), fs.iter().map(|f| f.to_string()).collect())).collect()
}

/// The conformance fixture imports only what `verb-http-handler` brings with it: the `request` and `response`
/// interfaces, and the `compose` and base `object` (`set`, `set-at`) the HTTP Verbs checks drive. A function
/// behind its own token (`event.publish`; `object.set-at-if`, `remove`, `remove-at`, `set-bytes-at`) makes a server
/// without that token refuse the upload, so every HTTPV check fails there.
#[test]
fn the_conformance_probe_imports_no_gated_op() {
    let got = plugin_imports(&probe_bytes());
    // compose and object stay: the draft ties neither to verb-http-handler.
    let allowed = want(&[
        ("types", &[]),
        ("request", &["method", "header"]),
        ("response", &["set-status", "set-header", "set-content-type"]),
        ("object", &["set", "set-at"]),
        ("compose", &["invoke"]),
    ]);
    assert_eq!(got, allowed, "examples/http-probe imports something verb-http-handler does not imply");
}

/// The second fixture carries every op that needs a token of its own, so a host test that exercises
/// `publish`, `set-at-if`, `update-at`, `remove`, `delete` or `set-bytes-at` deploys it.
#[test]
fn the_gated_probe_imports_the_ops_behind_their_own_tokens() {
    let got = plugin_imports(&gated_probe_bytes());
    let all = want(&[
        ("types", &[]),
        ("request", &["method", "header"]),
        ("response", &["set-status", "set-header", "set-content-type"]),
        ("event", &["publish"]),
        (
            "object",
            &[
                "get",
                "get-at",
                "path",
                "set",
                "set-at",
                "set-at-if",
                "update-at",
                "update-at-if",
                "remove",
                "remove-at",
                "set-bytes-at",
                "set-subject-at",
                "delete",
                "delete-at",
            ],
        ),
        ("compose", &["invoke"]),
    ]);
    assert_eq!(got, all, "examples/http-probe-gated lost or gained an import");
}

/// The query conformance fixture adds `request.query` and `query-all` (`verb-http-query`) to the base probe and imports
/// nothing behind any other token, so a server that advertises `verb-http-query` alone accepts it.
#[test]
fn the_query_probe_imports_only_the_query_reads_beyond_the_base_probe() {
    let got = plugin_imports(&query_probe_bytes());
    let allowed = want(&[
        ("types", &[]),
        ("request", &["method", "header", "query", "query-all"]),
        ("response", &["set-status", "set-header", "set-content-type"]),
        ("object", &["set", "set-at"]),
        ("compose", &["invoke"]),
    ]);
    assert_eq!(got, allowed, "examples/http-probe-query lost or gained an import");
}

/// The write-scope conformance fixture: `object` only, no `event`, no gated object function.
const WSCOPE_PROBE_REL: &str =
    "../examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm";

fn wscope_probe_bytes() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(WSCOPE_PROBE_REL);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!("examples/obj-probe-wscope-sdk is not built ({}: {e}): run `scripts/build-examples.sh`", p.display())
    })
}

/// The write-scope cells (RESTACT_FIX_OBJPROBE) send `set`, `setat`, `get` and `getat`, so the fixture imports only
/// those. An interface or function behind another token (`event`, `get-bytes`, `query`, `shape`, `path`) makes a
/// server without that token refuse the upload, so every write-scope cell fails there. `types`, `log` and the
/// ambient `identity` are not gated.
#[test]
fn the_write_scope_probe_imports_only_the_base_object_ops() {
    let got = plugin_imports(&wscope_probe_bytes());
    assert_eq!(
        got.get("object"),
        want(&[("object", &["get", "get-at", "set", "set-at"])]).get("object"),
        "object imports: {got:?}"
    );
    let ambient: BTreeSet<&str> = ["types", "log", "identity", "object"].into_iter().collect();
    let extra: Vec<&String> = got.keys().filter(|i| !ambient.contains(i.as_str())).collect();
    assert!(extra.is_empty(), "the write-scope probe imports interfaces behind other tokens: {extra:?}");
}

/// The same bound without a build: the manifest asks the SDK for the `object` world and nothing else, so no
/// `event`, `http` or `compose` import can arrive through a feature.
#[test]
fn the_write_scope_probe_manifest_asks_for_the_object_world_only() {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/obj-probe-wscope-sdk/Cargo.toml");
    let toml = std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("examples/obj-probe-wscope-sdk is missing ({}: {e})", p.display()));
    let dep = toml.lines().find(|l| l.trim_start().starts_with("restact-sdk")).expect("a restact-sdk dependency");
    let compact: String = dep.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(compact.contains("features=[\"object\"]"), "restact-sdk must be on the object feature alone: {dep}");
}
