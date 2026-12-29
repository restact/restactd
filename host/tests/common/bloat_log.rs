use std::io::Write;
use std::path::Path;

/// Takes the object index log past the fold threshold with add and delete pairs, leaving what it
/// lists unchanged. No process may be writing. Returns the log's length.
pub(crate) fn bloat_log(data_dir: &Path) -> u64 {
    let path = data_dir.join("store/objects.log");
    let dead: Vec<String> = (0..500).map(|i| format!("dead/{i:0>100}")).collect();
    let line = |op: &str| {
        let json = serde_json::json!({ op: dead }).to_string();
        format!("{:08x} {json}\n", crc32fast::hash(json.as_bytes()))
    };
    let pair = line("add") + &line("del");
    let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    for _ in 0..24 {
        file.write_all(pair.as_bytes()).unwrap();
    }
    let len = file.metadata().unwrap().len();
    assert!(len > 2 * 1024 * 1024, "control: the log is past the threshold");
    len
}
