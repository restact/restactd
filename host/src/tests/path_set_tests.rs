//! `PathSet` against a `BTreeSet` model, and what a write to a shared one copies.

use std::collections::BTreeSet;
use std::ops::Bound;

use crate::store::path_set::{copied_take, PathSet, Range, CHUNK};

/// A fixed sequence (xorshift), so a failure repeats.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn path(i: usize) -> String {
    format!("p/{i:05}")
}

/// A range `BTreeSet` accepts when `lo <= hi`, and not both excluded at one point.
fn bounds<'a>(lo: &'a str, hi: &'a str, kinds: (usize, usize)) -> (Bound<&'a str>, Bound<&'a str>) {
    let bound = |kind: usize, at: &'a str| match kind {
        0 => Bound::Included(at),
        1 => Bound::Excluded(at),
        _ => Bound::Unbounded,
    };
    (bound(kinds.0, lo), bound(kinds.1, hi))
}

#[track_caller]
fn assert_same(set: &PathSet, model: &BTreeSet<String>, rng: &mut Rng, what: &str) {
    set.check();
    assert_eq!(set.len(), model.len(), "{what}: len");
    assert_eq!(set.is_empty(), model.is_empty(), "{what}: is_empty");
    assert!(set.iter().eq(model.iter()), "{what}: iter");
    assert!(set.iter().rev().eq(model.iter().rev()), "{what}: iter from the back");
    let all: Vec<&String> = model.iter().collect();
    for _ in 0..40 {
        // Ends on stored paths, between them and outside them; the stored ones reach every chunk border.
        let mut end = || match rng.below(4) {
            0 => path(rng.below(30_000)),
            1 => format!("{}+", path(rng.below(30_000))),
            2 if !all.is_empty() => all[rng.below(all.len())].clone(),
            _ => ["", "p", "q"][rng.below(3)].to_string(),
        };
        let (a, b) = (end(), end());
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        for kinds in (0..3).flat_map(|l| (0..3).map(move |h| (l, h))) {
            if lo == hi && kinds == (1, 1) {
                continue;
            }
            if lo < hi && kinds.0 < 2 && kinds.1 < 2 {
                let crossed = set.range::<str, _>(bounds(&hi, &lo, kinds));
                assert_eq!(crossed.count(), 0, "{what}: from {hi} to {lo}");
            }
            let r = bounds(&lo, &hi, kinds);
            let want: Vec<&String> = model.range::<str, _>(r).collect();
            assert!(set.range::<str, _>(r).eq(want.iter().copied()), "{what}: range {r:?}");
            assert!(set.range::<str, _>(r).rev().eq(want.iter().rev().copied()), "{what}: range {r:?} from the back");
            // Both ends of one iterator, as they meet.
            let (mut got, mut exp) = (set.range::<str, _>(r), want.iter().copied());
            for step in 0.. {
                let (g, e) = match step % 3 {
                    0 => (got.next(), exp.next()),
                    _ => (got.next_back(), exp.next_back()),
                };
                assert_eq!(g, e, "{what}: range {r:?}, step {step}");
                if e.is_none() {
                    break;
                }
            }
        }
    }
}

#[test]
fn a_path_set_behaves_as_a_btree_set() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    // Even numbers, so every odd one is a gap; full chunks to start from.
    let mut model: BTreeSet<String> = (0..5 * CHUNK).map(|i| path(2 * i)).collect();
    let mut set: PathSet = model.iter().cloned().collect();
    assert_same(&set, &model, &mut rng, "built");

    // One run of inserts in one place, to split a chunk many times over.
    for i in 0..2 * CHUNK {
        let p = format!("{}-{i:05}", path(2 * CHUNK));
        assert_eq!(set.insert(p.clone()), model.insert(p));
    }
    assert_same(&set, &model, &mut rng, "split");

    let held = (set.clone(), model.clone());
    for i in 0..6000 {
        let p = path(rng.below(12 * CHUNK));
        if rng.below(2) == 0 {
            assert_eq!(set.insert(p.clone()), model.insert(p), "insert, step {i}");
        } else {
            assert_eq!(set.remove(&p), model.remove(&p), "remove, step {i}");
        }
        if i % 50 == 0 {
            set.check();
        }
        let probe = path(rng.below(12 * CHUNK));
        assert_eq!(set.contains(&probe), model.contains(&probe), "contains, step {i}");
    }
    assert_same(&set, &model, &mut rng, "mixed");

    // Long runs of deletes, to empty chunks and merge small ones.
    let doomed: Vec<String> = model.iter().enumerate().filter(|(i, _)| i % 2000 > 40).map(|(_, p)| p.clone()).collect();
    for (i, p) in doomed.iter().enumerate() {
        assert!(set.remove(p) && model.remove(p), "remove {p}");
        if i % 50 == 0 {
            set.check();
        }
    }
    assert_same(&set, &model, &mut rng, "shrunk");
    assert_same(&held.0, &held.1, &mut rng, "the clone taken before");

    for p in model.clone() {
        assert!(set.remove(&p) && model.remove(&p), "remove {p}");
    }
    assert!(!set.remove("p/00000"), "removed from an empty set");
    assert_same(&set, &model, &mut rng, "emptied");
    assert!(set.insert(path(1)) && model.insert(path(1)));
    assert!(!set.insert(path(1)), "inserted twice");
    assert_same(&set, &model, &mut rng, "one again");
    set.clear();
    assert_eq!(set, PathSet::default());
    assert_eq!(Range::default().next(), None);
}

#[test]
fn a_path_set_takes_unsorted_and_repeated_input() {
    let mut rng = Rng(7);
    let paths: Vec<String> = (0..4 * CHUNK).map(|_| path(rng.below(3 * CHUNK))).collect();
    let model: BTreeSet<String> = paths.iter().cloned().collect();
    let set: PathSet = paths.into_iter().collect();
    assert_same(&set, &model, &mut rng, "unsorted");
    // Equality is of content, whatever way it was built.
    let mut other = PathSet::default();
    for p in model.iter().rev() {
        assert!(other.insert(p.clone()));
    }
    assert_eq!(set, other);
    assert!(other.remove(model.first().unwrap()));
    assert_ne!(set, other);
}

#[test]
fn a_write_to_a_shared_set_copies_one_chunk() {
    let built: PathSet = (0..50 * CHUNK).map(path).collect();
    let mut grown = built.clone();
    for i in 0..3 * CHUNK {
        grown.insert(format!("{}+{i:05}", path(CHUNK / 2)));
    }
    let mut shrunk = grown.clone();
    for i in (0..30 * CHUNK).filter(|i| i % 8 != 0) {
        shrunk.remove(&path(i));
    }
    for (what, mut set) in [("built", built), ("grown", grown), ("shrunk", shrunk)] {
        copied_take();
        let held = set.clone();
        assert_eq!(copied_take(), 0, "{what}: a clone copied paths");
        let len = set.len();
        // A quarter chunk over, for a neighbour merged into a small one.
        let most = CHUNK + CHUNK / 4;
        for (op, at) in [("insert", path(CHUNK / 2) + "-x"), ("remove", path(40 * CHUNK))] {
            let before = set.clone();
            let changed = match op {
                "insert" => set.insert(at),
                _ => set.remove(&at),
            };
            let copied = copied_take();
            assert!(changed, "{what}: the {op} changed nothing");
            assert!(copied > 0 && copied <= most, "{what}, {op}: copied {copied} of {len} paths, at most {most}");
            assert_ne!(set, before, "{what}: a held set changed with the {op}");
            assert!(set.chunks_not_in(&before) <= 2, "{what}, {op}: more chunks rebuilt than changed");
        }
        assert_eq!(held.len(), len, "{what}: a held set changed under its reader");
        assert_eq!(set.len(), len);
    }
}

#[test]
fn a_small_chunk_is_joined_to_a_neighbour() {
    let mut set: PathSet = (0..2 * CHUNK).map(path).collect();
    for i in (CHUNK / 4..CHUNK).chain(CHUNK..CHUNK + CHUNK / 4) {
        assert!(set.remove(&path(i)));
    }
    assert_eq!(set.check(), 2);
    let held = set.clone();
    copied_take();
    assert!(set.remove(&path(0)));
    assert_eq!(set.check(), 1, "not joined");
    assert_eq!(copied_take(), CHUNK, "both chunks are copied, once each");
    assert_eq!((held.check(), held.len()), (2, CHUNK), "a held set changed under its reader");

    // A neighbour without room is left alone.
    let mut set: PathSet = (0..2 * CHUNK).map(path).collect();
    for i in 0..CHUNK - 1 {
        assert!(set.remove(&path(i)));
        assert_eq!(set.check(), 2, "after {i}");
    }
}
