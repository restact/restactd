//! The declarations a process-isolation worker follows: the ones it loaded when it started (ADR-0019).

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::tests::set_subject_tests::{self as guest, Fx};

/// Says on the flag object named by the input that the call got here, and returns once the test lets it go on. A
/// composed call writes the flag, so the write is stored at its return at either level.
const MEET: &str = r#"
function invoke(i) {
  obj.set("own", "during");
  obj.set("kept", "during");
  compose(i + ":run", "multi\nset started 1");
  while (String(obj.getAt(i, "go") || "") !== "1") {}
  return "met";
}
"#;

fn owner_only() -> String {
    json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] }).to_string()
}

/// Writes the declarations of `{root}/{id}:keep`: `own` instance and `kept` shared, or none.
async fn declare(fx: &Fx, name: &str, some: bool) {
    let acl = json!({ "read": ["public"], "write": ["public"] });
    let props = if some {
        json!([{ "name": "own", "acl": acl }, { "name": "kept", "scope": "shared", "acl": acl }])
    } else {
        json!([])
    };
    // A closed declaration is not dropped while an object is stored, so it is opened first.
    if !some {
        let open = json!([{ "name": "own", "acl": acl }, { "name": "kept", "scope": "instance", "acl": acl }]);
        put_props(fx, name, open).await;
    }
    put_props(fx, name, props).await;
}

async fn put_props(fx: &Fx, name: &str, props: Value) {
    let body = json!({ "dataProperties": props }).to_string();
    let path = format!("{}/{{id}}:keep/props", fx.root);
    let r = fx.call("PUT", &path, Some(&fx.alice), Some("application/json"), body.into_bytes()).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] declare: {}", r.text);
}

async fn deploy(fx: &Fx, name: &str, verb: &str, more: &str, src: &str) {
    let q = format!(
        "modules?verb={}/{{id}}:{verb}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000&fuel=50000000000{more}",
        fx.root
    );
    let r = fx.call("POST", &q, Some(&fx.alice), Some("text/javascript"), src.as_bytes().to_vec()).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{name}] deploy {verb}: {}", r.text);
}

/// `own` and `kept` on the object's row and in the shared state of its pattern.
fn stored(fx: &Fx, object: &str) -> [Option<Value>; 4] {
    let (row, shared) = (fx.attrs(object), fx.attrs(&format!("@shared/{}/{{id}}", fx.root)));
    [row.get("own").cloned(), row.get("kept").cloned(), shared.get("own").cloned(), shared.get("kept").cloned()]
}

async fn cells(atomic: bool) {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    // A worker inherits the database URL and would open the database in place of the fixture's store.
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        crate::tests::require_artifact::skip("process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let cfg = guest::Cfg { atomic, ..Default::default() };
    let lanes = guest::lanes(&probe, &runner, true, cfg).await;
    assert!(!lanes.is_empty(), "the host binary that runs as the worker was not built");
    for (name, fx) in lanes {
        deploy(&fx, &name, "keep", "", r#"function invoke(i){ return "ok"; }"#).await;
        declare(&fx, &name, true).await;
        let object = fx.p("o");
        fx.seed(&object, &owner_only(), json!({ "x": "1" })).await;
        let said = |v: &str| Some(json!(v));

        let lines = fx.run(Some(&fx.alice), "run", &object, "set own one\nset kept one").await;
        assert_eq!(lines, ["ok", "ok"], "[{name}] declared");
        assert_eq!(stored(&fx, &object), [said("one"), None, None, said("one")], "[{name}] declared");

        declare(&fx, &name, false).await;
        let lines = fx.run(Some(&fx.alice), "run", &object, "set own two\nset kept two").await;
        assert_eq!(lines, ["ok", "ok"], "[{name}] removed before the call");
        assert_eq!(stored(&fx, &object), [said("two"), said("two"), None, said("one")], "[{name}] removed before");

        declare(&fx, &name, true).await;
        deploy(&fx, &name, "meet", "&calls=*:run", MEET).await;
        let (other, flag) = (fx.p("m"), fx.p("flag"));
        fx.seed(&other, &owner_only(), json!({ "x": "1" })).await;
        fx.seed(&flag, &owner_only(), json!({ "x": "1" })).await;
        let path = format!("{other}:meet");
        let call = fx.call("POST", &path, Some(&fx.alice), Some("text/plain"), flag.clone().into_bytes());
        let change = async {
            let limit = Instant::now() + Duration::from_secs(25);
            while !fx.attrs(&flag).contains_key("started") {
                assert!(Instant::now() < limit, "[{name}] the call never got to the flag");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            declare(&fx, &name, false).await;
            fx.seed(&flag, &owner_only(), json!({ "go": "1" })).await;
        };
        let (r, ()) = tokio::join!(call, change);
        assert_eq!(r.status, StatusCode::OK, "[{name}] removed after the worker started: {}", r.text);
        let got = stored(&fx, &other);
        assert_eq!(got, [said("during"), None, None, said("during")], "[{name}] as the worker loaded it");
    }
}

/// `own` takes at most `max` bytes; the limit is lowered while a worker runs.
async fn limit_cells(atomic: bool) {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        crate::tests::require_artifact::skip("process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let cfg = guest::Cfg { atomic, ..Default::default() };
    let lanes = guest::lanes(&probe, &runner, true, cfg).await;
    assert!(!lanes.is_empty(), "the host binary that runs as the worker was not built");
    for (name, fx) in lanes {
        let limit = |max: u64| {
            let acl = json!({ "read": ["public"], "write": ["public"] });
            json!([{ "name": "own", "acl": acl, "maxBytes": max }])
        };
        deploy(&fx, &name, "keep", "", r#"function invoke(i){ return "ok"; }"#).await;
        put_props(&fx, &name, limit(6)).await;
        deploy(&fx, &name, "meet", "&calls=*:run", MEET).await;
        let (other, flag) = (fx.p("m"), fx.p("flag"));
        fx.seed(&other, &owner_only(), json!({ "x": "1" })).await;
        fx.seed(&flag, &owner_only(), json!({ "x": "1" })).await;
        let path = format!("{other}:meet");
        let call = fx.call("POST", &path, Some(&fx.alice), Some("text/plain"), flag.clone().into_bytes());
        let change = async {
            let until = Instant::now() + Duration::from_secs(25);
            while !fx.attrs(&flag).contains_key("started") {
                assert!(Instant::now() < until, "[{name}] the call never got to the flag");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            put_props(&fx, &name, limit(3)).await;
            fx.seed(&flag, &owner_only(), json!({ "go": "1" })).await;
        };
        let (r, ()) = tokio::join!(call, change);
        assert_eq!(r.status, StatusCode::OK, "[{name}] the limit the worker loaded: {}", r.text);
        assert_eq!(fx.attrs(&other).get("own"), Some(&json!("during")), "[{name}] stored");

        let lines = fx.run(Some(&fx.alice), "run", &other, "set own during\nset own abc").await;
        let codes: Vec<String> = lines.iter().map(|l| guest::split(l).0).collect();
        assert_eq!(codes, ["object-too-large", "ok"], "[{name}] the next call follows the new limit");
        assert_eq!(fx.attrs(&other).get("own"), Some(&json!("abc")), "[{name}] stored");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_follows_the_limit_it_loaded() {
    limit_cells(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_of_the_atomic_level_follows_the_limit_it_loaded() {
    limit_cells(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_follows_the_declarations_it_loaded() {
    cells(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_of_the_atomic_level_follows_the_declarations_it_loaded() {
    cells(true).await;
}
