//! The server gives each account a share of its instance pool (restactd#2891). At the defaults that is 512 memories, so
//! of one call tree whose verbs have 256 each two frames fit and a third is refused. A worker has no pool to share.

use crate::c7a_host::{http, HostProc};

const IDENTITY: &str = "X-Forwarded-User";

/// A component with 256 memories that calls `child` and passes its answer on, or answers nothing.
fn many_memories(child: Option<&str>) -> Vec<u8> {
    let extra = "(core instance (instantiate $mem))".repeat(255);
    let (import, lower, core_import, with, call) = match child {
        None => Default::default(),
        Some(c) => (
            r#"(import "rest-act:plugin/compose@0.1.0" (instance $comp
                (type $e (record (field "code" string) (field "message" string)))
                (export "invocation-error" (type $e2 (eq $e)))
                (export "invoke" (func (param "verb" string) (param "input" (list u8))
                    (result (result (list u8) (error $e2)))))))"#,
            r#"(core func $inv (canon lower (func $comp "invoke") (memory (core memory $libc "memory"))
                (realloc (core func $libc "realloc"))))"#,
            r#"(import "h" "compose" (func $compose (param i32 i32 i32 i32 i32)))"#,
            r#"(with "h" (instance (export "compose" (func $inv))))"#,
            format!(
                "i32.const 2048 i32.const {} i32.const 0 i32.const 0 i32.const 256 call $compose i32.const 256 return",
                c.len()
            ),
        ),
    };
    let data = child.map(|c| format!(r#"(data (i32.const 2048) "{c}")"#)).unwrap_or_default();
    wat::parse_str(format!(
        r#"(component
          {import}
          (core module $mem (memory 1))
          {extra}
          (core module $libc
            (memory (export "memory") 1)
            {data}
            (global $bump (mut i32) (i32.const 4096))
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $p i32)
              global.get $bump local.set $p
              global.get $bump local.get 3 i32.add global.set $bump
              local.get $p))
          (core instance $libc (instantiate $libc))
          {lower}
          (core module $m {core_import} (func (export "invoke") (param i32 i32) (result i32) {call} i32.const 0))
          (core instance $i (instantiate $m {with}))
          (type $err0 (record (field "code" string) (field "message" string)))
          (export $err "invocation-error" (type $err0))
          (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
          (func (export "invoke") (type $f) (canon lift (core func $i "invoke")
            (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

fn deploy(h: &HostProc, route: &str, child: Option<&str>) {
    let calls = child.map(|c| format!("&calls={c}")).unwrap_or_default();
    let mut r = http()
        .post(format!("{}/act/modules?verb={route}&kind=action&wall_ms=30000{calls}", h.base))
        .header("Content-Type", "application/wasm")
        .header(IDENTITY, "alice")
        .send(&many_memories(child)[..])
        .expect("deploy");
    let body = r.body_mut().read_to_string().unwrap_or_default();
    assert_eq!(r.status().as_u16(), 201, "{route}: {body}");
}

fn call(h: &HostProc, route: &str) -> (u16, Option<String>, String) {
    let mut r = http().post(format!("{}/act/{route}", h.base)).header(IDENTITY, "alice").send("x").expect("invoke");
    let retry = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
    (r.status().as_u16(), retry, r.body_mut().read_to_string().unwrap_or_default())
}

#[test]
fn an_account_past_its_share_of_the_pool_gets_429() {
    for isolated in [false, true] {
        let mut env = vec![("RESTACT_TRUSTED_IDENTITY_HEADER", IDENTITY)];
        if isolated {
            env.push(("RESTACT_ISOLATION", "process"));
        }
        let h = HostProc::start(&env);
        let made = http()
            .put(format!("{}/act/many", h.base))
            .header("Content-Type", "application/json")
            .header(IDENTITY, "alice")
            .send("{}")
            .expect("put");
        assert_eq!(made.status().as_u16(), 201, "the object the verbs are bound to");
        deploy(&h, "many:c", None);
        deploy(&h, "many:b", Some("many:c"));
        deploy(&h, "many:a", Some("many:b"));

        let two = call(&h, "many:b");
        assert_eq!(two.0, 200, "isolated={isolated}: two frames are the share: {two:?}");
        let (status, retry, body) = call(&h, "many:a");
        if isolated {
            assert_eq!(status, 200, "a worker has no pool: {body}");
            continue;
        }
        assert_eq!((status, retry.as_deref()), (429, Some("1")), "a third frame passes the share: {body}");
        assert!(body.contains(r#""quota""#) && body.contains("instance pool"), "{body}");
        // Refused or not, a tree gives everything back.
        assert_eq!(call(&h, "many:b").0, 200);
    }
}
