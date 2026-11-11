// The component shapes `tests/pool-parity.json` names. The runner's unit tests include this file and
// the harness mounts it, so both sides build identical bytes; the vector's sha256 pins them.
// Only `//` comments: the file is `include!`d, where `//!` is not allowed.

/// The world's `invoke` export, lifted from a trivial core module (the harness fixtures' text).
pub const INVOKE: &str = r#"
  (core module $m
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#;

fn instances(module: &str, k: usize) -> String {
    (0..k).map(|_| format!("(core instance (instantiate {module}))")).collect()
}

fn root(body: String) -> Vec<u8> {
    wat::parse_str(format!("(component {body}{INVOKE})")).expect("a pool shape is valid WAT")
}

/// One module with `g` defined i64 globals, instantiated `k` times (`k = 0`: present, never instantiated).
pub fn globals(g: usize, k: usize) -> Vec<u8> {
    root(format!("(core module $x {}){}", "(global i64 (i64.const 0))".repeat(g), instances("$x", k)))
}

/// One module with `f` empty functions, all named in one `(elem declare func ...)`, instantiated `k` times.
pub fn escaped_funcs(f: usize, k: usize) -> Vec<u8> {
    let funcs = "(func)".repeat(f);
    let names: Vec<String> = (0..f).map(|i| i.to_string()).collect();
    root(format!("(core module $x {funcs} (elem declare func {})){}", names.join(" "), instances("$x", k)))
}

/// A nested component holding `globals(g, 1)`'s module, instantiated `k` times.
pub fn nested(g: usize, k: usize) -> Vec<u8> {
    let inner = format!("(component $n (core module $x {}) (core instance (instantiate $x)))", "(global i64 (i64.const 0))".repeat(g));
    root(format!("{inner}{}", "(instance (instantiate $n))".repeat(k)))
}

/// One memory and `s` one-byte active data segments, instantiated `k` times.
pub fn data_segments(s: usize, k: usize) -> Vec<u8> {
    root(format!("(core module $x (memory 1) {}){}", r#"(data (i32.const 0) "x")"#.repeat(s), instances("$x", k)))
}

/// `n` defined tables of `min` elements each, instantiated `k` times.
pub fn tables(n: usize, min: u64, k: usize) -> Vec<u8> {
    root(format!("(core module $x {}){}", format!("(table {min} funcref)").repeat(n), instances("$x", k)))
}

/// `n` defined memories of `pages` pages each, instantiated `k` times.
pub fn memories(n: usize, pages: u64, k: usize) -> Vec<u8> {
    root(format!("(core module $x {}){}", format!("(memory {pages})").repeat(n), instances("$x", k)))
}

/// Build the component an entry of the vector describes.
pub fn build(e: &serde_json::Value) -> Vec<u8> {
    let n = |key: &str| e[key].as_u64().unwrap_or_else(|| panic!("entry {} lacks {key}", e["name"]));
    let (k, shape) = (n("k") as usize, e["shape"].as_str().expect("shape"));
    match shape {
        "globals" => globals(n("g") as usize, k),
        "escaped_funcs" => escaped_funcs(n("f") as usize, k),
        "nested" => nested(n("g") as usize, k),
        "data_segments" => data_segments(n("s") as usize, k),
        "tables" => tables(n("n") as usize, n("min"), k),
        "memories" => memories(n("n") as usize, n("pages"), k),
        other => panic!("unknown shape {other}"),
    }
}
