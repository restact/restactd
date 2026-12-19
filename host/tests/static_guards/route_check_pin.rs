//! Pins that `serve()` runs `HostBuilder::check_routes()` before it takes the custom
//! routes, so a `register_route` path under `/act` stops the host at startup. A
//! source-order scan, like the `adr0100_b6_*` log-site pins: deleting or moving the
//! call below `take_routes()` turns it red.

use std::path::PathBuf;

#[test]
fn serve_checks_registered_routes_before_taking_them() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/server/serve.rs");
    let text = std::fs::read_to_string(&path).expect("read src/server/serve.rs");
    let serve = text.find("async fn serve(").expect("serve() exists");
    let body = &text[serve..];
    let check = body.find("builder.check_routes()").expect("serve() must call builder.check_routes()");
    let take = body.find("builder.take_routes()").expect("serve() takes the routes");
    assert!(check < take, "check_routes() must run before take_routes() in serve()");
    let after = &body[check..check + 400];
    assert!(
        after.contains("fatal:") && after.contains("return Err(BootError::refused"),
        "a failed check must be a logged refusal returned as an error: {after}"
    );
}
