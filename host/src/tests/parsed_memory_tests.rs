//! The parsed-size estimate against resident memory (restactd#2360). Each shape is measured in its own process.
#![cfg(target_os = "linux")]

use std::process::Command;

use crate::strict_json::{from_slice, parsed_size};

const SHAPE: &str = "RESTACT_TEST_PARSED_SHAPE";
const SHAPES: [&str; 12] = [
    "text",
    "numbers",
    "small-objects",
    "keys-1024",
    "past-power-of-two",
    "records-6",
    "records-11",
    "records-12",
    "list-1",
    "list-2",
    "list-4",
    "nested-lists",
];

fn joined(n: usize, item: impl Fn(usize) -> String) -> String {
    (0..n).map(item).collect::<Vec<_>>().join(",")
}

/// `n` objects of `members` numeric fields.
fn records(n: usize, members: usize) -> String {
    let one = format!("{{{}}}", joined(members, |i| format!("\"f{i}\":0")));
    format!("[{}]", joined(n, |_| one.clone()))
}

/// `n` copies of one short array.
fn lists(n: usize, one: &str) -> String {
    format!("[{}]", joined(n, |_| one.into()))
}

/// JSON text for one shape, within the parser's count ceilings and tens of MiB once parsed.
fn text_of(shape: &str) -> String {
    match shape {
        "text" => format!("\"{}\"", "x".repeat(48 << 20)),
        "numbers" => format!("[{}]", joined(1_000_000, |_| "0".into())),
        "small-objects" => format!("[{}]", joined(60_000, |_| r#"{"a":0}"#.into())),
        "keys-1024" => {
            let one = format!("{{{}}}", joined(1024, |i| format!("\"k{i:04}\":0")));
            format!("[{}]", joined(500, |_| one.clone()))
        }
        "past-power-of-two" => {
            let one = format!("[{}]", joined(65, |_| "0".into()));
            format!("[{}]", joined(12_000, |_| one.clone()))
        }
        "records-6" => records(50_000, 6),
        "records-11" => records(30_000, 11),
        "records-12" => records(20_000, 12),
        // A power of two of items, so the outer array has no unused slots to hide a shortfall in.
        "list-1" => lists(1 << 18, "[0]"),
        "list-2" => lists(1 << 18, "[0,0]"),
        "list-4" => lists(1 << 17, "[0,0,0,0]"),
        "nested-lists" => lists(1 << 16, "[[[0]]]"),
        other => panic!("unknown shape {other}"),
    }
}

/// Anonymous bytes of this process, resident or swapped: code pages faulted in by the parse are not the value.
fn resident() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("status");
    let kib = |name: &str| -> usize {
        let line = status.lines().find(|l| l.starts_with(name)).expect(name);
        line.split_whitespace().nth(1).expect("kB").parse().expect("number")
    };
    (kib("RssAnon:") + kib("VmSwap:")) * 1024
}

/// Runs only as the child of the test below. The text is alive across both readings, so it is not counted.
#[test]
#[ignore = "started by parsed_size_matches_resident_memory in its own process"]
fn parsed_memory_child() {
    let Ok(shape) = std::env::var(SHAPE) else { return };
    let text = text_of(&shape);
    let before = resident();
    let value = from_slice(text.as_bytes()).expect("parses");
    let after = resident();
    println!("parsed-memory {shape} measured={} estimate={}", after.saturating_sub(before), parsed_size(&value));
    drop((value, text));
}

#[test]
fn parsed_size_matches_resident_memory() {
    let mut wrong = Vec::new();
    for shape in SHAPES {
        let out = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "tests::parsed_memory_tests::parsed_memory_child", "--ignored", "--nocapture"])
            .env(SHAPE, shape)
            // A fixed threshold keeps glibc from retaining outgrown buffers, so held memory is what is read.
            .env("MALLOC_MMAP_THRESHOLD_", "131072")
            .output()
            .expect("child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().find_map(|l| l.split_once(&format!("parsed-memory {shape} "))).map(|(_, l)| l);
        let line = line.unwrap_or_else(|| panic!("{shape}: the child measured nothing: {stdout}"));
        let field = |name: &str| -> f64 {
            let v = line.split_whitespace().find_map(|w| w.strip_prefix(name)).expect("field");
            v.parse().expect("number")
        };
        let (measured, estimate) = (field("measured="), field("estimate="));
        println!("{shape}: measured {measured} estimate {estimate} ratio {:.3}", estimate / measured);
        assert!(measured > f64::from(8 << 20), "{shape}: too little was measured: {measured}");
        if !(estimate >= 0.95 * measured && estimate <= 1.5 * measured) {
            wrong.push(format!("{shape}: estimate {estimate} is {:.3} of {measured} measured", estimate / measured));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
