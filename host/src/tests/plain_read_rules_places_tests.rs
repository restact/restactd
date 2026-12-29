//! The three-attempt rule holds for the inherited value, the site read and both halves of an object shape.

use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use crate::tests::grants_tests::backends;
use crate::tests::plain_read_rules_tests::{reader, set_up, stop, Place, OWNER};
use crate::tests::plain_read_rules_turns_tests::{held, TURNS};
use crate::tests::running_read_rules_case_tests::declare;
use crate::tests::running_read_rules_tests::{Cfg, Fx};

/// Holds the reader after each of its first `changes.len()` store reads and runs `apply` with that change there.
/// `arm` puts a hook on the next read and `begin` lets the reader go. Returns its answer and the holds reached.
pub(super) fn under<T>(
    arm: impl Fn(Box<dyn FnOnce() + Send>),
    begin: impl FnOnce() -> JoinHandle<T>,
    changes: &[&[&str]],
    apply: impl Fn(&[&str]),
) -> (T, usize) {
    let (mut reached, mut go, hook) = stop();
    arm(hook);
    let thread = begin();
    let mut made = 0;
    for (i, list) in changes.iter().enumerate() {
        if !held(&reached, &thread) {
            break;
        }
        made += 1;
        apply(list);
        let release: Sender<()> = go.clone();
        if i + 1 < changes.len() {
            let (next_reached, next_go, hook) = stop();
            arm(hook);
            (reached, go) = (next_reached, next_go);
        }
        let _ = release.send(());
    }
    (thread.join().expect("reader thread"), made)
}

#[tokio::test]
async fn an_inherited_a_site_and_a_shape_read_are_refused_after_three_changes_in_a_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for place in [Place::Ancestor, Place::SiteRead, Place::ShapeName, Place::ShapeChild] {
            for t in &TURNS {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let s = set_up(fx, place, t.read).await;
                let read = reader(&s);
                let (out, made) = under(
                    |hook| match place {
                        // The children's rows are loaded in batches.
                        Place::ShapeChild => s.fx.fault.after_next_load(hook),
                        _ => s.fx.fault.after_next_get_attrs(&s.row, hook),
                    },
                    || std::thread::spawn(read),
                    t.changes,
                    |list| declare(&s.fx, &s.keep, "instance", false, list, OWNER),
                );
                if out != t.want || made != t.changes.len() {
                    wrong.push(format!(
                        "[{}] {place:?} {}: {out:?} after {made} holds, want {:?}",
                        b.name, t.name, t.want
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
