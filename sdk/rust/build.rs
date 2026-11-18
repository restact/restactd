//! Generates the `rest-act:plugin@0.1.0` guest bindings for the world the enabled Cargo
//! feature selects (ADR-0036). The result lands in `OUT_DIR` and `src/lib.rs` includes it.

fn main() {
    let on = |f: &str| std::env::var_os(format!("CARGO_FEATURE_{}", f.to_uppercase())).is_some();
    // `event` implies `object` (see Cargo.toml), so `object` is checked after `event`.
    // `http` selects the smallest curated HTTP world that includes the capability worlds (ADR-0161 D24).
    let world = if on("http") {
        match (on("object"), on("compose"), on("event")) {
            (_, true, _) | (_, _, true) => "plugin-object-compose-event-http-handler",
            (true, false, false) => "plugin-object-http-handler",
            (false, false, false) => "plugin-http-handler",
        }
    } else {
        match (on("object"), on("compose"), on("event")) {
            (_, false, true) => "plugin-object-event",
            (_, true, true) => "plugin-object-compose-event",
            (true, false, false) => "plugin-object",
            (true, true, false) => "plugin-object-compose",
            (false, true, false) => "plugin-compose",
            (false, false, false) => "plugin",
        }
    };
    println!("cargo:rustc-env=RESTACT_SDK_WORLD={world}");
    let opts = wit_bindgen_rust::Opts {
        pub_export_macro: true,
        export_macro_name: Some("__export_verb_impl".to_string()),
        default_bindings_module: Some("restact_sdk::bindings".to_string()),
        ..Default::default()
    };
    let generated = opts.build().generate_to_out_dir(Some(world)).and_then(|from| {
        let to = std::path::Path::new(&std::env::var("OUT_DIR")?).join("bindings.rs");
        std::fs::copy(from, to)?;
        Ok(())
    });
    if let Err(e) = generated {
        eprintln!("restact-sdk: generating bindings for world `{world}` failed: {e:#}");
        std::process::exit(1);
    }
    println!("cargo:rerun-if-changed=build.rs");
}
