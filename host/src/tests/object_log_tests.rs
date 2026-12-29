//! The object index log's format and rules (#2357): what a reader accepts, drops and refuses.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::object_log::{
    append, catch_up, encode, encode_line, fold, is_append_in_doubt, read_at_most, wants_fold, CatchUp, Change,
    LogView, OBJECT_LOG_FILE,
};
use crate::store::is_object_index_fault;

const MIB: u64 = 1024 * 1024;

fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(OBJECT_LOG_FILE);
    (dir, path)
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

fn load(path: &Path) -> (LogView, CatchUp) {
    let mut view = LogView::default();
    let got = catch_up(path, &mut view).expect("catch_up");
    (view, got)
}

fn fresh(path: &Path) -> BTreeSet<String> {
    load(path).0.paths.as_ref().clone()
}

/// What a writer does: catch up, append, catch up to apply its own line.
fn write_change(path: &Path, view: &mut LogView, change: Change<'_>) -> u64 {
    catch_up(path, view).expect("catch_up before append");
    let written = append(path, view.tail(), &change).expect("append");
    catch_up(path, view).expect("catch_up after append");
    written
}

fn push_raw(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new().append(true).open(path).unwrap().write_all(bytes).unwrap();
}

fn add_line(paths: &[&str]) -> Vec<u8> {
    encode_line(&Change::add(paths)).unwrap()
}

fn del_line(paths: &[&str]) -> Vec<u8> {
    encode_line(&Change::del(paths)).unwrap()
}

/// CRC-32 (IEEE), written out here so the format is pinned without the module's own helper.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn framed(json: &str) -> String {
    format!("{:08x} {json}\n", crc32(json.as_bytes()))
}

fn header_json(epoch: &str, base: usize) -> String {
    format!(r#"{{"format":"restact-objects/1","epoch":"{epoch}","base":{base}}}"#)
}

/// The JSON of each line, after checking its frame.
fn records(bytes: &[u8]) -> Vec<String> {
    let text = std::str::from_utf8(bytes).expect("the log is UTF-8");
    assert!(text.ends_with('\n'), "every record ends with a newline");
    text[..text.len() - 1]
        .split('\n')
        .map(|line| {
            let (crc, json) = line.split_at(9);
            assert_eq!(crc, format!("{:08x} ", crc32(json.as_bytes())), "bad frame on {line:?}");
            json.to_string()
        })
        .collect()
}

fn epoch_of(bytes: &[u8]) -> String {
    let header: serde_json::Value = serde_json::from_str(&records(bytes)[0]).unwrap();
    header["epoch"].as_str().unwrap().to_string()
}

/// Byte offset of the start of each line.
fn line_starts(bytes: &[u8]) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(bytes.iter().enumerate().filter(|(i, b)| **b == b'\n' && i + 1 < bytes.len()).map(|(i, _)| i + 1));
    starts
}

fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("obj/{i:05}")).collect()
}

fn refs(paths: &[String]) -> Vec<&str> {
    paths.iter().map(String::as_str).collect()
}

#[test]
fn a_hand_built_file_is_read() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926, "the test's own CRC-32");
    let (_dir, path) = scratch();
    let base = framed(r#"{"add":["a","b"]}"#);
    let file = format!(
        "{}{base}{}{}",
        framed(&header_json("0123456789abcdef0123456789abcdef", base.len())),
        framed(r#"{"add":["c"]}"#),
        framed(r#"{"del":["a"]}"#),
    );
    fs::write(&path, file).unwrap();
    let (view, got) = load(&path);
    assert_eq!(*view.paths, set(&["b", "c"]));
    assert!(!got.torn);
}

#[test]
fn what_is_written_has_the_fixed_bytes() {
    let (_dir, path) = scratch();
    let mut view = LogView::default();
    let written = write_change(&path, &mut view, Change::add(&["a", "b"]));
    let created = fs::read(&path).unwrap();
    assert_eq!(written, created.len() as u64, "creating the file writes all of it");
    let epoch = epoch_of(&created);
    assert!(epoch.len() == 32 && epoch.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "epoch {epoch:?}");
    let add = r#"{"add":["a","b"]}"#;
    assert_eq!(records(&created), [header_json(&epoch, framed(add).len()), add.to_string()]);

    let written = write_change(&path, &mut view, Change::del(&["a"]));
    let after = fs::read(&path).unwrap();
    assert_eq!(&after[..created.len()], &created[..], "an append leaves what is there");
    assert_eq!(&after[created.len()..], framed(r#"{"del":["a"]}"#).as_bytes());
    assert_eq!(written, (after.len() - created.len()) as u64);

    assert_eq!(del_line(&["a"]), framed(r#"{"del":["a"]}"#).into_bytes());
    assert_eq!(add_line(&["a", "b"]), framed(add).into_bytes());
}

#[test]
fn encode_is_a_whole_file_of_bounded_lines() {
    let (_dir, path) = scratch();
    for n in [0, 1, 1000, 1001, 2500] {
        let paths = numbered(n);
        let bytes = encode(&refs(&paths)).unwrap();
        let lines = records(&bytes);
        let header_len = framed(&lines[0]).len();
        assert_eq!(lines[0], header_json(&epoch_of(&bytes), bytes.len() - header_len), "{n} paths");
        let mut held = Vec::new();
        for json in &lines[1..] {
            let line: serde_json::Value = serde_json::from_str(json).unwrap();
            let adds = line["add"].as_array().expect("an add line");
            assert!(!adds.is_empty() && adds.len() <= 1000, "{n} paths: a line holds {}", adds.len());
            held.extend(adds.iter().map(|p| p.as_str().unwrap().to_string()));
        }
        assert_eq!(held, paths);
        fs::write(&path, &bytes).unwrap();
        assert_eq!(fresh(&path).len(), n);
    }
    assert_ne!(epoch_of(&encode(&["a"]).unwrap()), epoch_of(&encode(&["a"]).unwrap()), "each file has its own epoch");
}

#[test]
fn a_missing_file_is_the_empty_view() {
    let (_dir, path) = scratch();
    let (mut view, got) = load(&path);
    assert!(view.paths.is_empty() && !got.torn);
    assert!(!path.exists(), "reading creates nothing");

    write_change(&path, &mut view, Change::add(&["a"]));
    fs::remove_file(&path).unwrap();
    catch_up(&path, &mut view).unwrap();
    assert!(view.paths.is_empty());
}

#[test]
fn round_trip() {
    let (_dir, path) = scratch();
    let mut writer = LogView::default();
    let mut follower = LogView::default();
    let steps: [(Change<'_>, &[&str]); 5] = [
        (Change::add(&["a", "b"]), &["a", "b"]),
        (Change::add(&["c/d"]), &["a", "b", "c/d"]),
        (Change::del(&["a", "c/d"]), &["b"]),
        (Change::add(&["a"]), &["a", "b"]),
        // Naming a path twice, or one already present or absent, leaves it listed once or not at all.
        (Change::add(&["a", "e", "e"]), &["a", "b", "e"]),
    ];
    for (change, want) in steps {
        write_change(&path, &mut writer, change);
        catch_up(&path, &mut follower).unwrap();
        assert_eq!(*writer.paths, set(want));
        assert_eq!(*follower.paths, set(want));
        assert_eq!(fresh(&path), set(want));
    }
    write_change(&path, &mut writer, Change::del(&["zz", "e"]));
    catch_up(&path, &mut follower).unwrap();
    assert_eq!(*follower.paths, set(&["a", "b"]));
    assert_eq!(fresh(&path), set(&["a", "b"]));
}

#[test]
fn escapes() {
    let (_dir, path) = scratch();
    let long = "a".repeat(1024);
    let long_wide = "é".repeat(512);
    let paths = [
        "q\"uote",
        "back\\slash",
        "trailing\\",
        "new\nline",
        "cr\r\nlf",
        "tab\tand\u{1}control",
        "sep\u{2028}and\u{2029}",
        "héllo/日本/🎉",
        "{\"add\":[\"x\"]}",
        long.as_str(),
        long_wide.as_str(),
    ];
    let mut view = LogView::default();
    for p in paths {
        write_change(&path, &mut view, Change::add(&[p]));
    }
    let bytes = fs::read(&path).unwrap();
    assert_eq!(records(&bytes).len(), paths.len() + 1, "one line each, after the header");
    assert_eq!(*view.paths, set(&paths));
    assert_eq!(fresh(&path), set(&paths));

    fs::write(&path, encode(&paths).unwrap()).unwrap();
    assert_eq!(records(&fs::read(&path).unwrap()).len(), 2);
    assert_eq!(fresh(&path), set(&paths));

    let mut view = LogView::default();
    write_change(&path, &mut view, Change::del(&paths));
    assert_eq!(records(&fs::read(&path).unwrap()).len(), 3);
    assert!(fresh(&path).is_empty());
}

#[test]
fn every_cut_of_the_last_line_is_torn() {
    let (_dir, path) = scratch();
    let mut head = encode(&["a"]).unwrap();
    head.extend(add_line(&["b"]));
    let last = add_line(&["cc", "dd"]);
    let without = set(&["a", "b"]);
    fs::write(&path, &head).unwrap();
    let (at_head, _) = load(&path);

    for n in 0..last.len() {
        let mut bytes = head.clone();
        bytes.extend_from_slice(&last[..n]);
        fs::write(&path, &bytes).unwrap();

        let (view, got) = load(&path);
        assert_eq!(*view.paths, without, "cut at {n}");
        assert_eq!(got.torn, n > 0, "cut at {n}");
        let mut follower = at_head.clone();
        let got = catch_up(&path, &mut follower).unwrap();
        assert_eq!(*follower.paths, without, "cut at {n}, following");
        assert_eq!(got.torn, n > 0, "cut at {n}, following");
        assert_eq!(fs::read(&path).unwrap(), bytes, "reading repairs nothing");

        append(&path, view.tail(), &Change::add(&["e"])).expect("append over a torn line");
        let (after, got) = load(&path);
        assert_eq!(*after.paths, set(&["a", "b", "e"]), "cut at {n}");
        assert!(!got.torn, "cut at {n}: the partial line is gone");
    }
}

#[test]
fn a_whole_last_line_with_a_bad_checksum_is_torn() {
    let (_dir, path) = scratch();
    let mut bytes = encode(&["a"]).unwrap();
    let mut last = add_line(&["b"]);
    let at = last.iter().position(|&c| c == b'b').unwrap();
    last[at] = b'z';
    bytes.extend(last);
    fs::write(&path, &bytes).unwrap();
    let (view, got) = load(&path);
    assert_eq!(*view.paths, set(&["a"]));
    assert!(got.torn);
}

fn assert_refused(path: &Path, view: &mut LogView, what: &str) {
    let bytes = fs::read(path).unwrap();
    let before = view.paths.clone();
    let e = match catch_up(path, view) {
        Ok(_) => panic!("{what}: accepted, holding {} paths", view.paths.len()),
        Err(e) => e,
    };
    assert!(is_object_index_fault(&e), "{what}: not an object-index fault: {e}");
    assert!(e.to_string().contains(OBJECT_LOG_FILE), "{what}: does not name the file: {e}");
    assert_eq!(view.paths, before, "{what}: the view changed");
    assert_eq!(fs::read(path).unwrap(), bytes, "{what}: the file changed");
}

#[test]
fn damage_elsewhere_refuses() {
    let (_dir, path) = scratch();
    let paths = numbered(2500);
    let base = encode(&refs(&paths)).unwrap();
    let base_starts = line_starts(&base);
    assert_eq!(base_starts.len(), 4, "a header and three base lines");

    // Inside the JSON and inside the checksum of the line starting at "start".
    let flips = |good: &[u8], start: usize, what: &str| {
        for at in [start + 2, start + 14] {
            let mut bytes = good.to_vec();
            bytes[at] = if bytes[at] == b'0' { b'1' } else { b'0' };
            fs::write(&path, &bytes).unwrap();
            assert_refused(&path, &mut LogView::default(), &format!("{what}, byte {at}"));
        }
    };
    flips(&base, base_starts[0], "the header");
    flips(&base, base_starts[1], "the first base line");
    flips(&base, base_starts[3], "the last base line, with nothing after it");

    let mut appended = base.clone();
    appended.extend(add_line(&["x"]));
    appended.extend(add_line(&["y"]));
    flips(&appended, base.len(), "a middle line");

    // The newline before the last line: two whole records would otherwise pass for one torn one.
    let at = base.len() + add_line(&["x"]).len() - 1;
    let mut bytes = appended.clone();
    assert_eq!(bytes[at], b'\n');
    bytes[at] = b'0';
    fs::write(&path, &bytes).unwrap();
    assert_refused(&path, &mut LogView::default(), "a damaged newline");

    // A base line was written whole or not at all, so a short one is damage.
    fs::write(&path, &base[..base.len() - 5]).unwrap();
    assert_refused(&path, &mut LogView::default(), "a cut base line");

    fs::write(&path, b"").unwrap();
    assert_refused(&path, &mut LogView::default(), "a zero-byte file");
}

#[test]
fn a_file_cut_inside_the_base_at_a_line_boundary_refuses() {
    let (_dir, path) = scratch();
    let base = encode(&refs(&numbered(2500))).unwrap();
    for start in line_starts(&base).into_iter().skip(1) {
        fs::write(&path, &base[..start]).unwrap();
        assert_refused(&path, &mut LogView::default(), &format!("cut at byte {start}"));
    }
}

#[test]
fn a_whole_line_that_is_not_a_record_refuses() {
    let (_dir, path) = scratch();
    for json in [
        "{}",
        r#"{"add":[]}"#,
        r#"{"add":[],"del":[]}"#,
        r#"[["b"]]"#,
        r#"{"put":["b"]}"#,
        r#"{"add":["b"],"del":["b"]}"#,
        r#"{"add":["b","a"],"del":["c","a"]}"#,
        r#"{"add":["b"],"put":["c"]}"#,
        r#"{"del":["a"],"put":["c"]}"#,
        r#"{"add":"b"}"#,
        r#"{"add":[1]}"#,
        r#"["b"]"#,
        "not json",
    ] {
        let good = encode(&["a"]).unwrap();
        for after in [Vec::new(), add_line(&["c"])] {
            let bytes = [good.clone(), framed(json).into_bytes(), after].concat();
            fs::write(&path, &bytes).unwrap();
            assert_refused(&path, &mut LogView::default(), json);
            fs::write(&path, &good).unwrap();
            let (mut view, _) = load(&path);
            fs::write(&path, &bytes).unwrap();
            assert_refused(&path, &mut view, &format!("{json}, following"));
        }
    }
}

#[test]
fn a_view_that_meets_damage_keeps_what_it_had() {
    let (_dir, path) = scratch();
    fs::write(&path, encode(&["a"]).unwrap()).unwrap();
    let (mut view, _) = load(&path);

    let mut bad = add_line(&["b"]);
    bad[0] = if bad[0] == b'0' { b'1' } else { b'0' };
    push_raw(&path, &add_line(&["before"]));
    push_raw(&path, &bad);
    push_raw(&path, &add_line(&["after"]));
    assert_refused(&path, &mut view, "a bad line followed by a good one");
    assert_eq!(*view.paths, set(&["a"]));

    fs::write(&path, b"").unwrap();
    assert_refused(&path, &mut view, "a file emptied under a loaded view");
}

#[test]
fn a_replaced_last_line_is_noticed() {
    let (_dir, path) = scratch();
    fs::write(&path, encode(&["a"]).unwrap()).unwrap();
    let cut = fs::metadata(&path).unwrap().len();
    push_raw(&path, &add_line(&["bbbb"]));
    let (mut view, _) = load(&path);

    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(cut).unwrap();
    let mut shorter = view.clone();
    catch_up(&path, &mut shorter).unwrap();
    assert_eq!(*shorter.paths, set(&["a"]), "the file was cut back");

    assert_eq!(add_line(&["cccc"]).len(), add_line(&["bbbb"]).len());
    push_raw(&path, &add_line(&["cccc"]));
    let got = catch_up(&path, &mut view).unwrap();
    let (len, line) = (fs::metadata(&path).unwrap().len(), add_line(&["cccc"]).len() as u64);
    assert!(len >= 128, "the header probe is a full one");
    assert_eq!(got.bytes_read, 128 + line + len, "the header probe, the changed line, then the whole file");
    assert_eq!(*view.paths, set(&["a", "cccc"]));
    assert_eq!(*view.paths, fresh(&path));
}

#[test]
fn a_fold_is_noticed() {
    let (_dir, path) = scratch();
    let mut writer = LogView::default();
    write_change(&path, &mut writer, Change::add(&["a", "b"]));
    write_change(&path, &mut writer, Change::add(&["c"]));
    let mut old = writer.clone();
    write_change(&path, &mut writer, Change::del(&["a"]));

    let old_epoch = epoch_of(&fs::read(&path).unwrap());
    let written = fold(&path, &writer).expect("fold");
    let folded = fs::read(&path).unwrap();
    assert_eq!(written, folded.len() as u64);
    assert_ne!(epoch_of(&folded), old_epoch);

    assert!(catch_up(&path, &mut old).unwrap().reloaded);
    assert_eq!(*old.paths, set(&["b", "c"]));
    assert_eq!(*old.paths, fresh(&path));

    // Same paths, same length, same last line: only the epoch differs.
    let mut same = old.clone();
    fold(&path, &old).unwrap();
    assert!(catch_up(&path, &mut same).unwrap().reloaded);
    assert_eq!(*same.paths, set(&["b", "c"]));
    write_change(&path, &mut same, Change::add(&["d"]));
    assert_eq!(fresh(&path), set(&["b", "c", "d"]));
}

#[test]
fn appending_reads_and_writes_only_the_tail() {
    let cost = |n: usize| {
        let (_dir, path) = scratch();
        let paths = numbered(n);
        fs::write(&path, encode(&refs(&paths)).unwrap()).unwrap();
        let (mut view, _) = load(&path);
        let written = append(&path, view.tail(), &Change::add(&["obj/again"])).unwrap();
        let got = catch_up(&path, &mut view).unwrap();
        assert!(!got.reloaded, "{n} paths: an append must not force a reload");
        assert_eq!(view.paths.len(), n + 1);
        assert!(written > 0 && got.bytes_read >= written, "{n} paths: wrote {written}, read {}", got.bytes_read);
        written + got.bytes_read
    };
    let (small, large) = (cost(10), cost(5000));
    assert!(small.abs_diff(large) < 64, "10 paths cost {small} bytes, 5,000 cost {large}");
}

#[test]
fn a_read_stops_at_the_length_it_was_given() {
    let (_dir, path) = scratch();
    fs::write(&path, b"0123456789").unwrap();
    assert_eq!(read_at_most(&mut fs::File::open(&path).unwrap(), 4).unwrap(), b"0123");
}

/// A `/proc` command line reports a length of 0 and still has bytes: a file longer than its length
/// taken before the read, without a second writer.
#[cfg(target_os = "linux")]
#[test]
fn a_load_takes_no_more_than_the_length_it_saw() {
    use crate::tests::kill_on_drop::SpawnOwned as _;
    use std::os::unix::process::CommandExt;

    let (_dir, path) = scratch();
    let log = String::from_utf8(encode(&["a"]).unwrap()).unwrap();
    let mut child = std::process::Command::new("sleep").arg0(&log).arg("30").spawn_owned().unwrap();
    let cmdline = PathBuf::from(format!("/proc/{}/cmdline", child.id()));
    // Empty for a moment while the child execs.
    for _ in 0..500 {
        if fs::read(&cmdline).is_ok_and(|b| b.starts_with(log.as_bytes())) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let seen = (fs::read(&cmdline), fs::metadata(&cmdline).map(|m| m.len()));
    std::os::unix::fs::symlink(&cmdline, &path).unwrap();
    let mut view = LogView::default();
    let got = catch_up(&path, &mut view);
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(seen.0.unwrap().starts_with(log.as_bytes()), "setup: the file holds a whole log");
    assert_eq!(seen.1.unwrap(), 0, "setup: and reports no length");
    assert!(got.is_err(), "read past the length: {} paths", view.paths.len());
}

#[test]
fn an_idle_catch_up_after_a_fold_reads_no_base_line() {
    let (_dir, path) = scratch();
    let long: Vec<String> = (0..1000).map(|i| format!("obj/{i:0>1000}")).collect();
    let mut view = LogView::default();
    write_change(&path, &mut view, Change::add(&refs(&long)));
    fold(&path, &view).unwrap();
    catch_up(&path, &mut view).unwrap();
    let got = catch_up(&path, &mut view).unwrap();
    assert!(!got.reloaded && !got.torn);
    assert!(got.bytes_read <= 128, "read {}", got.bytes_read);
}

#[test]
fn a_replaced_last_line_with_the_same_crc_is_noticed() {
    let (_dir, path) = scratch();
    let (one, other) = (add_line(&["tmp/yolrhmnb"]), add_line(&["tmp/8bx30gkf"]));
    assert_eq!((one.len(), &one[..8]), (other.len(), &other[..8]), "the two lines collide");
    fs::write(&path, encode(&["a"]).unwrap()).unwrap();
    let cut = fs::metadata(&path).unwrap().len();
    push_raw(&path, &one);
    let (mut view, _) = load(&path);
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(cut).unwrap();
    push_raw(&path, &other);
    catch_up(&path, &mut view).unwrap();
    assert_eq!(*view.paths, set(&["a", "tmp/8bx30gkf"]));
}

#[test]
fn a_reload_counts_what_the_failed_resume_read() {
    let (_dir, path) = scratch();
    let mut view = LogView::default();
    // Long enough that the header probe stops short of the end.
    write_change(&path, &mut view, Change::add(&[&"a".repeat(64)]));
    let len = fold(&path, &view).unwrap();
    let got = catch_up(&path, &mut view).unwrap();
    assert!(got.reloaded);
    assert_eq!(got.bytes_read, len + 128, "the header probe, then the whole file");
}

#[test]
fn a_followed_delete_can_want_a_fold() {
    let (_dir, path) = scratch();
    let paths: Vec<String> = (0..20_000).map(|i| format!("obj/{i:0>40}")).collect();
    let mut bytes = encode(&refs(&paths)).unwrap();
    fs::write(&path, &bytes).unwrap();
    let (mut view, _) = load(&path);
    assert!(!wants_fold(&view));
    for chunk in refs(&paths).chunks(1000) {
        bytes.extend(del_line(chunk));
    }
    fs::write(&path, &bytes).unwrap();
    assert!(!catch_up(&path, &mut view).unwrap().reloaded);
    assert!(view.paths.is_empty());
    assert!(wants_fold(&view), "the view that followed the deletes");
    assert!(wants_fold(&load(&path).0), "a fresh view");
}

#[test]
fn dead_lines_fold_at_once_and_creates_later() {
    let (_dir, path) = scratch();

    // Creates alone: far past the empty base plus 1 MiB, every line live.
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut bytes = encode(&[]).unwrap();
    for i in 0..100_000usize {
        let p: String = [i / (62 * 62), i / 62 % 62, i % 62].map(|c| char::from(ALPHABET[c])).iter().collect();
        bytes.extend(add_line(&[&p]));
    }
    fs::write(&path, &bytes).unwrap();
    let (view, _) = load(&path);
    assert_eq!(view.paths.len(), 100_000);
    assert!(bytes.len() as u64 > 2 * MIB);
    assert!(wants_fold(&view), "creates alone want a fold past the base plus 1 MiB");

    // Dead lines under the 1 MiB allowance.
    let churn = |bytes: &mut Vec<u8>, upto: u64| {
        let pair = [add_line(&["x"]), del_line(&["x"])].concat();
        while (bytes.len() as u64) < upto {
            bytes.extend_from_slice(&pair);
        }
    };
    let mut bytes = encode(&[]).unwrap();
    churn(&mut bytes, MIB - 1024);
    fs::write(&path, &bytes).unwrap();
    assert!(!wants_fold(&load(&path).0), "under 1 MiB");

    // Past it, with enough live paths that the fold needs more than one line.
    let live = numbered(2500);
    let mut bytes = encode(&refs(&live)).unwrap();
    let upto = 2 * bytes.len() as u64 + 2 * MIB;
    churn(&mut bytes, upto);
    fs::write(&path, &bytes).unwrap();
    let (mut view, _) = load(&path);
    assert!(wants_fold(&view));

    let written = fold(&path, &view).expect("fold");
    let folded = fs::read(&path).unwrap();
    assert_eq!(written, folded.len() as u64);
    catch_up(&path, &mut view).unwrap();
    assert!(!wants_fold(&view), "a folded file wants no fold");
    assert_eq!(*view.paths, set(&refs(&live)));
    assert_eq!(*view.paths, fresh(&path));
    let lines = records(&folded);
    assert_eq!(lines.len(), 4, "a header and three lines for 2,500 paths");
    for json in &lines[1..] {
        let line: serde_json::Value = serde_json::from_str(json).unwrap();
        assert!(line["add"].as_array().unwrap().len() <= 1000);
    }
}

#[test]
fn an_ordinary_failure_is_not_in_doubt() {
    let (dir, _) = scratch();
    let path = dir.path().join("no-such-dir").join(OBJECT_LOG_FILE);
    let e = append(&path, LogView::default().tail(), &Change::add(&["a"])).expect_err("no directory to write into");
    assert!(!is_append_in_doubt(&e), "nothing was written: {e}");
}

fn mixed_line(add: &[&str], del: &[&str]) -> Vec<u8> {
    encode_line(&Change { add, del }).unwrap()
}

#[test]
fn a_mixed_line_has_fixed_bytes() {
    let json = r#"{"add":["c","d"],"del":["a","b"]}"#;
    assert_eq!(mixed_line(&["c", "d"], &["a", "b"]), framed(json).into_bytes());
    // A record with one list leaves the other out, so it keeps the bytes it always had.
    assert_eq!(mixed_line(&["a"], &[]), framed(r#"{"add":["a"]}"#).into_bytes());
    assert_eq!(mixed_line(&[], &["a"]), framed(r#"{"del":["a"]}"#).into_bytes());

    let (_dir, path) = scratch();
    let mut view = LogView::default();
    write_change(&path, &mut view, Change::add(&["a", "b"]));
    let before = fs::read(&path).unwrap();
    let written = write_change(&path, &mut view, Change { add: &["c", "d"], del: &["a", "b"] });
    let after = fs::read(&path).unwrap();
    assert_eq!(&after[..before.len()], &before[..]);
    assert_eq!(&after[before.len()..], framed(json).as_bytes());
    assert_eq!(written, (after.len() - before.len()) as u64);
}

#[test]
fn a_mixed_change_creates_a_file_holding_its_adds() {
    let (_dir, path) = scratch();
    let mut view = LogView::default();
    write_change(&path, &mut view, Change { add: &["a"], del: &["b"] });
    let bytes = fs::read(&path).unwrap();
    assert_eq!(records(&bytes)[1..], [r#"{"add":["a"]}"#.to_string()]);
    assert_eq!(fresh(&path), set(&["a"]));
}

#[test]
fn a_hand_built_mixed_record_is_read() {
    let (_dir, path) = scratch();
    let base = framed(r#"{"add":["a","b"]}"#);
    let header = framed(&header_json("0123456789abcdef0123456789abcdef", base.len()));
    fs::write(&path, format!("{header}{base}")).unwrap();
    let (mut follower, _) = load(&path);
    push_raw(&path, framed(r#"{"add":["c"],"del":["a","zz"]}"#).as_bytes());
    catch_up(&path, &mut follower).expect("following a mixed record");
    assert_eq!(*follower.paths, set(&["b", "c"]));
    assert_eq!(fresh(&path), set(&["b", "c"]));
    // One empty list beside a full one is read, though no writer sends it.
    push_raw(&path, framed(r#"{"add":[],"del":["b"]}"#).as_bytes());
    catch_up(&path, &mut follower).expect("an empty list beside a full one");
    assert_eq!(*follower.paths, set(&["c"]));
    assert_eq!(fresh(&path), set(&["c"]));
}

#[test]
fn mixed_records_round_trip() {
    let (_dir, path) = scratch();
    let mut writer = LogView::default();
    let mut follower = LogView::default();
    let steps: [(Change<'_>, &[&str]); 4] = [
        (Change::add(&["a", "b"]), &["a", "b"]),
        (Change { add: &["c"], del: &["a"] }, &["b", "c"]),
        (Change { add: &["a", "d"], del: &["b", "c"] }, &["a", "d"]),
        // Adding a listed path and deleting an absent one change nothing.
        (Change { add: &["a"], del: &["zz"] }, &["a", "d"]),
    ];
    for (change, want) in steps {
        write_change(&path, &mut writer, change);
        catch_up(&path, &mut follower).unwrap();
        assert_eq!(*writer.paths, set(want));
        assert_eq!(*follower.paths, set(want));
        assert_eq!(fresh(&path), set(want));
    }
}

#[test]
fn every_cut_of_a_mixed_last_line_loses_all_of_it() {
    let (_dir, path) = scratch();
    let head = encode(&["a", "b"]).unwrap();
    let last = mixed_line(&["cc", "dd"], &["a"]);
    let without = set(&["a", "b"]);
    fs::write(&path, &head).unwrap();
    let (at_head, _) = load(&path);

    for n in 0..last.len() {
        let bytes = [&head[..], &last[..n]].concat();
        fs::write(&path, &bytes).unwrap();
        let (view, got) = load(&path);
        assert_eq!(*view.paths, without, "cut at {n}");
        assert_eq!(got.torn, n > 0, "cut at {n}");
        let mut follower = at_head.clone();
        catch_up(&path, &mut follower).unwrap();
        assert_eq!(*follower.paths, without, "cut at {n}, following");
    }
    fs::write(&path, [&head[..], &last[..]].concat()).unwrap();
    assert_eq!(fresh(&path), set(&["b", "cc", "dd"]), "the whole line applies all of it");
}

/// The count of live paths decides folding, and shows only there.
#[test]
fn the_live_count_follows_mixed_records() {
    let long = |prefix: &str, n: usize| -> Vec<String> { (0..n).map(|i| format!("{prefix}/{i:0>40}")).collect() };
    let follow = |base: &[String], tail: Vec<u8>| {
        let (_dir, path) = scratch();
        fs::write(&path, encode(&refs(base)).unwrap()).unwrap();
        let (mut view, _) = load(&path);
        push_raw(&path, &tail);
        assert!(!catch_up(&path, &mut view).unwrap().reloaded);
        let loaded = load(&path).0;
        assert_eq!(view.paths, loaded.paths);
        (view.paths.len(), wants_fold(&view), wants_fold(&loaded))
    };

    // The deletes of mixed records are counted out, leaving the file mostly dead.
    let old = long("old", 20_000);
    let new = long("new", 20);
    let tail: Vec<u8> =
        refs(&old).chunks(1000).zip(refs(&new)).flat_map(|(gone, added)| mixed_line(&[added], gone)).collect();
    assert_eq!(follow(&old, tail), (20, true, true), "deletes in mixed records");

    // Their adds are counted in: left out, this file would look all dead. The base is large enough
    // that what is appended stays under it plus 1 MiB, so growth alone wants no fold.
    let gone = long("old", 19_000);
    let added = long("new", 19_000);
    let tail: Vec<u8> =
        refs(&added).chunks(1000).zip(refs(&gone).chunks(1000)).flat_map(|(adds, del)| mixed_line(adds, del)).collect();
    let base = encode(&refs(&gone)).unwrap().len();
    assert!(tail.len() as u64 > MIB && (tail.len() as u64) < base as u64 + MIB, "setup: {} on {base}", tail.len());
    assert_eq!(follow(&gone, tail), (19_000, false, false), "adds in mixed records");
}

/// The length past which creates alone want a fold: the end of the base, the base again, and 1 MiB.
fn growth_limit(file: &[u8]) -> u64 {
    let header: serde_json::Value = serde_json::from_str(&records(file)[0]).unwrap();
    let header_len = file.iter().position(|b| *b == b'\n').unwrap() as u64 + 1;
    let base = header["base"].as_u64().unwrap();
    header_len + base + base + MIB
}

/// One-path `add` lines taking `file` to exactly `len` bytes, each naming a new path.
fn grow_to(file: &mut Vec<u8>, len: u64, prefix: &str) -> usize {
    let line = add_line(&[&format!("{prefix}/{:06}", 0)]).len() as u64;
    let mut n = 0;
    while file.len() as u64 + 3 * line < len {
        file.extend(add_line(&[&format!("{prefix}/{n:06}")]));
        n += 1;
    }
    // Two more lines, padded to land on the byte.
    let rest = (len - file.len() as u64) as usize;
    for bytes in [rest / 2, rest - rest / 2] {
        // A line's length moves byte for byte with its path's digits.
        let digits = 6 + bytes - line as usize;
        file.extend(add_line(&[&format!("{prefix}/{n:0digits$}")]));
        n += 1;
    }
    assert_eq!(file.len() as u64, len, "setup");
    n
}

#[test]
fn creates_want_a_fold_past_the_base_plus_a_mebibyte() {
    for base_paths in [0, 2500] {
        let (_dir, path) = scratch();
        let mut file = encode(&refs(&numbered(base_paths))).unwrap();
        let limit = growth_limit(&file);
        for (len, want) in [(limit - 1, false), (limit, false), (limit + 1, true)] {
            let mut bytes = file.clone();
            let added = grow_to(&mut bytes, len, "new");
            fs::write(&path, &bytes).unwrap();
            let (view, _) = load(&path);
            assert_eq!(view.paths.len(), base_paths + added, "setup: every line is live");
            assert_eq!(wants_fold(&view), want, "{base_paths} in the base, {len} bytes, limit {limit}");
        }

        // The fold moves the base, and the next one is measured from it.
        grow_to(&mut file, limit + 1, "new");
        fs::write(&path, &file).unwrap();
        let (mut view, _) = load(&path);
        fold(&path, &view).expect("fold");
        catch_up(&path, &mut view).unwrap();
        assert!(!wants_fold(&view), "{base_paths}: a folded file wants no fold");
        let folded = fs::read(&path).unwrap();
        let next = growth_limit(&folded);
        assert!(next > limit, "{base_paths}: the limit follows the base: {limit} then {next}");
        for (len, want) in [(next, false), (next + 1, true)] {
            let mut bytes = folded.clone();
            grow_to(&mut bytes, len, "later");
            fs::write(&path, &bytes).unwrap();
            assert_eq!(wants_fold(&load(&path).0), want, "{base_paths}: after the fold, {len} of {next}");
        }
    }
}

#[test]
fn growing_from_empty_folds_a_few_times() {
    let (_dir, path) = scratch();
    fs::write(&path, encode(&[]).unwrap()).unwrap();
    let (mut view, _) = load(&path);
    let mut folds = 0;
    let paths = numbered(100_000);
    // Appended without a sync each: only the folds sync.
    for chunk in paths.chunks(100) {
        let lines: Vec<u8> = chunk.iter().flat_map(|p| add_line(&[p])).collect();
        push_raw(&path, &lines);
        catch_up(&path, &mut view).unwrap();
        if wants_fold(&view) {
            fold(&path, &view).expect("fold");
            catch_up(&path, &mut view).unwrap();
            folds += 1;
            assert!(folds <= 8, "folded a ninth time, at {} paths", view.paths.len());
            assert!(!wants_fold(&view), "a folded file wants no fold");
        }
    }
    assert!(folds >= 1, "never folded");
    assert_eq!(*view.paths, set(&refs(&paths)));
    assert_eq!(fresh(&path), set(&refs(&paths)));
}
