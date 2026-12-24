//! An `objects.log` for a seeded store (#2357): a header, then one `add` line, each line carrying
//! the CRC-32 of its JSON.

pub(crate) fn object_log<S: serde::Serialize>(paths: &[S]) -> Vec<u8> {
    let frame = |v: serde_json::Value| {
        let json = v.to_string();
        format!("{:08x} {json}\n", crc32fast::hash(json.as_bytes()))
    };
    let body = if paths.is_empty() { String::new() } else { frame(serde_json::json!({ "add": paths })) };
    let header = serde_json::json!({ "format": "restact-objects/1", "epoch": "0".repeat(32), "base": body.len() });
    (frame(header) + &body).into_bytes()
}
