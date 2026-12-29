//! restactd#2427: every binary write is sized as the object it would leave: the stored properties and the
//! reference the host adds. A write over a per-object cap is refused before its bytes are stored.

use std::sync::atomic::AtomicBool;
use std::sync::LazyLock;

use super::*;

/// Long enough that the reference outweighs one step of [`row_of`], whatever the cap.
static CTYPE: LazyLock<String> = LazyLock::new(|| format!("text/plain;a={}", "x".repeat(4_000)));

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Put,
    /// `set-bytes-at` from a verb bound elsewhere, stored at the call.
    SetBytesAt,
}

const EVERY_WRITE: [Write; 2] = [Write::Put, Write::SetBytesAt];

impl Write {
    async fn send(self, r: &Rig, who: &str, home: &str, path: &str, ctype: &str, bytes: &str) -> Answer {
        let (put, run) = (format!("/act/{path}"), format!("/act/{home}/x:run"));
        let request = match self {
            Write::Put => ("PUT", put.as_str(), ctype, bytes.to_string()),
            Write::SetBytesAt => ("POST", run.as_str(), "text/plain", format!("setbytesat {path} {ctype} {bytes}")),
        };
        answer(r, who, path, request, false).await
    }
}

/// The writes this run can send: `set-bytes-at` needs the obj-probe artifact.
fn writes(wasm: Option<&[u8]>) -> impl Iterator<Item = Write> + '_ {
    EVERY_WRITE.into_iter().filter(move |w| *w == Write::Put || wasm.is_some())
}

fn sha(bytes: &str) -> String {
    crate::store::sha256_hex(bytes.as_bytes())
}

fn with_reference(row: &Attrs, ctype: &str, bytes: &str) -> Attrs {
    let mut row = row.clone();
    let reference = [("$blob", sha(bytes)), ("$blob-type", ctype.to_string()), ("$blob-size", bytes.len().to_string())];
    row.extend(reference.map(|(k, v)| (k.to_string(), Value::from(v))));
    row
}

fn fits(row: &Attrs) -> bool {
    check_object_size_stamped(row, None, None).is_ok()
}

fn holds_bytes(r: &Rig, bytes: &str) -> bool {
    let read = r.st.store.get_blob_bounded(&sha(bytes), u64::MAX).expect("get_blob_bounded");
    !matches!(read, crate::store::BlobRead::Missing)
}

/// The owner's object at size `n` of the cap. The records are spread over short arrays, as the parsed size of one
/// long array doubles at once.
fn row_of(r: &Rig, cap: Cap, n: usize) -> Attrs {
    const EACH: usize = 64;
    let mut row = match cap {
        Cap::Parsed => (0..n.div_ceil(EACH)).map(|i| (format!("k{i}"), records(EACH.min(n - i * EACH)))).collect(),
        _ => cap.members(n),
    };
    row.extend([owner(r)]);
    row
}

/// The largest row of the cap's members that still has room for the reference to `bytes`.
fn edge(r: &Rig, cap: Cap, bytes: &str) -> usize {
    let room = |n: usize| fits(&with_reference(&row_of(r, cap, n), &CTYPE, bytes));
    let (mut lo, mut hi) = (1, 2 * cap.over(&r.owner));
    assert!(room(lo) && !room(hi), "{cap:?}: the search range holds the edge");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if room(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// The owner's own object at the edge of each cap: the last row with room takes the write, the next one, itself
/// under the cap, refuses it and is left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_write_is_sized_with_the_stored_properties() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None, None);
        let who = token(&r.owner);
        let (root, home) = (name("bs"), name("hm"));
        let _scratch = (scratch(&b, &root), scratch(&b, &home));
        deploy(&r, wasm.as_deref(), &root, &home).await;
        for write in writes(wasm.as_deref()) {
            for cap in EVERY_CAP {
                let cell = format!("[{}] {write:?} {cap:?}", b.name);
                let [under, over, _] = leaves(&root);
                let (taken, refused) = (format!("{under} bytes"), format!("{over}  bytes"));
                assert_eq!(taken.len() + 1, refused.len(), "{cell}: lengths of one width");
                let n = edge(&r, cap, &refused);

                let row = row_of(&r, cap, n);
                r.st.store.put_attrs(&under, &row).expect("seed");
                let got = write.send(&r, &who, &home, &under, &CTYPE, &taken).await;
                let blob = r.stored(&under).get("$blob").cloned();
                if !got.ok() || blob != Some(Value::from(sha(&taken))) || !holds_bytes(&r, &taken) {
                    failures.push(format!("{cell}: with room: {}", got.brief()));
                }

                let row = row_of(&r, cap, n + 1);
                assert!(fits(&row), "{cell}: the seeded row alone is under the cap");
                r.st.store.put_attrs(&over, &row).expect("seed");
                let got = write.send(&r, &who, &home, &over, &CTYPE, &refused).await;
                let says = got.body.contains("object-too-large") && got.body.contains(cap.says());
                if got.status != 413 || !says {
                    failures.push(format!("{cell}: over the cap: {}", got.brief()));
                }
                if holds_bytes(&r, &refused) {
                    failures.push(format!("{cell}: the refused bytes are stored"));
                }
                untouched(&r, &cell, &over, &row, &mut failures);
            }
        }
    }
    report(failures);
}

/// The new reference replaces the old one, so an object at the cap can still be given new bytes.
#[tokio::test(flavor = "multi_thread")]
async fn replacing_the_bytes_of_an_object_at_the_cap_fits() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None, None);
        let who = token(&r.owner);
        let (root, home) = (name("rb"), name("hm"));
        let _scratch = (scratch(&b, &root), scratch(&b, &home));
        deploy(&r, wasm.as_deref(), &root, &home).await;
        for write in writes(wasm.as_deref()) {
            for cap in EVERY_CAP {
                let cell = format!("[{}] {write:?} {cap:?}", b.name);
                let [path, ..] = leaves(&root);
                let (first, second) = (format!("{path} one"), format!("{path} two"));
                r.st.store.put_attrs(&path, &row_of(&r, cap, edge(&r, cap, &first))).expect("seed");
                for bytes in [&first, &second] {
                    let got = write.send(&r, &who, &home, &path, &CTYPE, bytes).await;
                    if !got.ok() || r.stored(&path).get("$blob") != Some(&Value::from(sha(bytes))) {
                        failures.push(format!("{cell}: {}", got.brief()));
                    }
                }
            }
        }
    }
    report(failures);
}

/// A write whose own reference is over the cap: refused at an absent path, and answered the same where the caller
/// cannot read what is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_over_the_cap_is_refused_and_answered_alike() {
    let wasm = have_probe();
    let bob = token(&name("bob"));
    let ctype = format!("text/plain;a={}", "x".repeat(1_200_000));
    let mut failures = Vec::new();
    for b in backends() {
        for write in writes(wasm.as_deref()) {
            for above in EVERY_ABOVE {
                let cell = format!("[{}] {write:?} {above:?}", b.name);
                let r = rig_on(b.store.clone(), false, None, None);
                let (root, home) = (name("br"), name("hm"));
                let _scratch = (scratch(&b, &root), scratch(&b, &home));
                deploy(&r, wasm.as_deref(), &root, &home).await;
                above.seed(&r, &root);
                let [absent, owned, _] = leaves(&root);
                let row = hidden(&r, &owned, above, true, &small());
                let bytes = format!("{root} bytes");
                let free = write.send(&r, &bob, &home, &absent, &ctype, &bytes).await;
                // Under a private ancestor the creation rule refuses first.
                if above != Above::Private && !(free.status == 413 && free.body.contains(Cap::Bytes.says())) {
                    failures.push(format!("{cell}: the absent path: {}", free.brief()));
                }
                untouched(&r, &cell, &absent, &Attrs::new(), &mut failures);
                let got = write.send(&r, &bob, &home, &owned, &ctype, &bytes).await;
                differ(&cell, "owned", &free, &got, &mut failures);
                untouched(&r, &cell, &owned, &row, &mut failures);
                if holds_bytes(&r, &bytes) {
                    failures.push(format!("{cell}: the refused bytes are stored"));
                }
            }
        }
    }
    report(failures);
}

/// The refusal comes before the bytes are handed to the store, not after with the bytes taken back.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_never_hands_its_bytes_to_the_store() {
    let mem = Arc::new(MemStore::new());
    let r = rig_on(mem.clone(), false, None, None);
    let who = token(&r.owner);
    let [under, over, _] = leaves(&name("bh"));
    let reached = Arc::new(AtomicBool::new(false));
    let flag = reached.clone();
    mem.blob_gc_hooks().after_next_pin(Box::new(move || flag.store(true, Ordering::SeqCst)));

    let n = edge(&r, Cap::Bytes, "bytes");
    r.st.store.put_attrs(&over, &row_of(&r, Cap::Bytes, n + 1)).expect("seed");
    let got = Write::Put.send(&r, &who, "", &over, &CTYPE, "bytes").await;
    assert_eq!(got.status, 413, "{}", got.brief());
    assert!(!reached.load(Ordering::SeqCst), "the refused write reached the blob store");

    r.st.store.put_attrs(&under, &row_of(&r, Cap::Bytes, n)).expect("seed");
    let got = Write::Put.send(&r, &who, "", &under, &CTYPE, "bytes").await;
    assert!(got.ok(), "control: {}", got.brief());
    assert!(reached.load(Ordering::SeqCst), "control: a stored write reaches it");
}
