//! The subjects an operator refuses (ADR-0225): the list's document and rules, and the copy this process refuses by.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

pub(crate) mod file;
pub(crate) mod reader;

/// The list's file in a data directory, beside `store/`.
pub(crate) const LIST_FILE: &str = "refused-subjects.json";

/// The most names the list holds: every call to an isolation worker carries them (ADR-0225 D2).
pub(crate) const MAX_NAMES: usize = 1000;

const MAX_NOTE_CHARS: usize = 500;

/// Whether the list accepts `name`; the error says why not.
pub(crate) fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("the name is empty");
    }
    if name.starts_with(char::is_whitespace) || name.ends_with(char::is_whitespace) {
        return Err("the name is blank or has whitespace at one end");
    }
    if name.chars().any(char::is_control) {
        return Err("the name holds a control character");
    }
    if name == "anonymous" {
        return Err("`anonymous` is the absence of a credential; configuration and policy govern it");
    }
    Ok(())
}

/// Whether the list accepts `note`: one line of at most 500 characters.
pub(crate) fn check_note(note: &str) -> Result<(), &'static str> {
    if note.contains(['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err("a note is one line");
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err("a note is at most 500 characters");
    }
    Ok(())
}

/// One refused name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) name: String,
    /// When the name was first refused, in Unix seconds.
    pub(crate) since: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
}

/// The file's JSON. It holds no count or checksum.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    refused: Vec<Entry>,
}

/// The list holds [`MAX_NAMES`] names already.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Full;

/// The whole list, in byte order of the names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct List(BTreeMap<String, Entry>);

impl List {
    /// Read the document. Anything else than a whole, well-formed list is an error, never a shorter list. Only the
    /// command enforces [`MAX_NAMES`]: a longer list written by hand is refused by in full.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let document: Document = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let mut list = Self::default();
        for entry in document.refused {
            check_name(&entry.name).map_err(|why| format!("an entry is not accepted: {why}"))?;
            if list.0.insert(entry.name.clone(), entry).is_some() {
                return Err("a name is listed twice".to_string());
            }
        }
        Ok(list)
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn from_entries(entries: impl IntoIterator<Item = Entry>) -> Self {
        Self(entries.into_iter().map(|e| (e.name.clone(), e)).collect())
    }

    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut bytes = serde_json::to_vec(&Document { refused: self.0.values().cloned().collect() })?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.0.values()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Entry> {
        self.0.get(name)
    }

    /// Refuse `name`. A listed name keeps its time; `note` replaces its note, `None` keeps it, `""` clears it.
    pub(crate) fn refuse(&mut self, name: &str, note: Option<&str>, now: u64) -> Result<(), Full> {
        let kept = |n: &str| (!n.is_empty()).then(|| n.to_string());
        if let Some(entry) = self.0.get_mut(name) {
            if let Some(note) = note {
                entry.note = kept(note);
            }
            return Ok(());
        }
        if self.0.len() >= MAX_NAMES {
            return Err(Full);
        }
        let entry = Entry { name: name.to_string(), since: now, note: note.and_then(kept) };
        self.0.insert(name.to_string(), entry);
        Ok(())
    }

    /// Take `name` off; `false` when it was not there.
    pub(crate) fn allow(&mut self, name: &str) -> bool {
        self.0.remove(name).is_some()
    }

    pub(crate) fn snapshot(&self) -> Refused {
        Refused::from_names(self.0.keys().cloned())
    }
}

/// An immutable set of refused names, cheap to clone; the empty set allocates nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Refused(Option<Arc<HashSet<String>>>);

impl Refused {
    pub(crate) fn from_names(names: impl IntoIterator<Item = String>) -> Self {
        let set: HashSet<String> = names.into_iter().collect();
        Self((!set.is_empty()).then(|| Arc::new(set)))
    }

    /// Byte by byte, as every subject comparison is.
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.0.as_ref().is_some_and(|set| set.contains(name))
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// The names, in no order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().flat_map(|set| set.iter().map(String::as_str))
    }

    /// How many names `next` adds to this set and takes from it.
    fn changes_to(&self, next: &Self) -> (usize, usize) {
        let empty = HashSet::new();
        let (old, new) = (self.0.as_deref().unwrap_or(&empty), next.0.as_deref().unwrap_or(&empty));
        (new.difference(old).count(), old.difference(new).count())
    }
}

/// The names this process refuses now. Empty until the server's reader, or a worker's caller, sets it.
static CURRENT: LazyLock<watch::Sender<Refused>> = LazyLock::new(|| watch::Sender::new(Refused::default()));

/// The set as this process has it now. Code inside a call tree asks [`of_tree`].
pub(crate) fn current() -> Refused {
    CURRENT.borrow().clone()
}

thread_local! {
    /// The set of the call tree this thread runs: its composed verbs and hooks run on it (ADR-0225 D6).
    static HELD: RefCell<Option<Refused>> = const { RefCell::new(None) };
}

/// The set the running call tree took when it began, or the current one outside a tree.
pub(crate) fn of_tree() -> Refused {
    HELD.with(|held| held.borrow().clone()).unwrap_or_else(current)
}

/// Decide by `set` on this thread until the guard drops.
pub(crate) fn hold(set: Refused) -> Held {
    Held(HELD.with(|held| held.replace(Some(set))))
}

/// Puts back what [`hold`] replaced.
pub(crate) struct Held(Option<Refused>);

impl Drop for Held {
    fn drop(&mut self) {
        let before = self.0.take();
        HELD.with(|held| *held.borrow_mut() = before);
    }
}

/// Woken when the set changes, for what is already open.
pub(crate) fn changes() -> watch::Receiver<Refused> {
    CURRENT.subscribe()
}

/// Replace the set, waking [`changes`] only when it differs. Returns how many names were added and removed.
pub(crate) fn publish(next: Refused) -> (usize, usize) {
    let mut changed = (0, 0);
    CURRENT.send_if_modified(|now| {
        changed = now.changes_to(&next);
        let differs = changed != (0, 0);
        if differs {
            *now = next;
        }
        differs
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_judged_by_the_lists_rules() {
        for name in ["sam", "Sam", "sub:sam", "sam smith", "client:ci", "-x", "Anonymous"] {
            assert_eq!(check_name(name), Ok(()), "{name:?}");
        }
        assert_eq!(check_name(&"n".repeat(6000)), Ok(()), "a subject has no length limit");
        for name in
            ["", " ", "\t", "\u{a0}", " sam", "sam ", "\u{2003}sam", "sam\u{a0}", "sa\tm", "sa\u{85}m", "anonymous"]
        {
            assert!(check_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_note_is_one_line_of_at_most_500_characters() {
        assert_eq!(check_note(&"é".repeat(500)), Ok(()));
        assert_eq!(check_note("a\tb"), Ok(()));
        assert!(check_note(&"é".repeat(501)).is_err());
        for note in ["a\nb", "a\r\nb", "a\u{2028}b"] {
            assert!(check_note(note).is_err(), "{note:?}");
        }
    }

    #[test]
    fn refusing_again_keeps_the_time_and_the_note_unless_one_is_given() {
        let mut list = List::default();
        list.refuse("sam", Some("left"), 10).unwrap();
        list.refuse("sam", None, 20).unwrap();
        let entry = list.get("sam").unwrap();
        assert_eq!((entry.since, entry.note.as_deref()), (10, Some("left")));
        list.refuse("sam", Some("back"), 30).unwrap();
        assert_eq!(list.get("sam").unwrap().note.as_deref(), Some("back"));
        list.refuse("sam", Some(""), 40).unwrap();
        assert_eq!(list.get("sam").unwrap().note, None);
        assert!(list.allow("sam"));
        assert!(!list.allow("sam"));
    }

    #[test]
    fn a_full_list_takes_no_new_name() {
        let mut list = List::default();
        for i in 0..MAX_NAMES {
            list.refuse(&format!("n{i}"), None, 1).unwrap();
        }
        assert_eq!(list.refuse("one-too-many", None, 1), Err(Full));
        assert_eq!(list.refuse("n0", Some("again"), 1), Ok(()));
        assert!(list.allow("n0"));
        assert_eq!(list.refuse("one-too-many", None, 1), Ok(()));
    }

    #[test]
    fn a_damaged_document_is_an_error_and_not_a_shorter_list() {
        let mut list = List::default();
        list.refuse("sam", Some("left"), 10).unwrap();
        list.refuse("kim", None, 11).unwrap();
        let bytes = list.to_bytes().unwrap();
        assert_eq!(List::parse(&bytes), Ok(list));
        let whole = bytes.trim_ascii_end();
        for cut in 0..whole.len() {
            assert!(List::parse(&whole[..cut]).is_err(), "cut after {cut}");
        }
        assert!(List::parse(&whole[1..]).is_err());
        for document in [
            r#"{}"#,
            r#"[]"#,
            r#"{"refused":[],"extra":1}"#,
            r#"{"refused":[{"name":"sam"}]}"#,
            r#"{"refused":[{"name":"sam","since":1,"until":2}]}"#,
            r#"{"refused":[{"name":"sam","since":1},{"name":"sam","since":2}]}"#,
            r#"{"refused":[{"name":" sam","since":1}]}"#,
            r#"{"refused":[{"name":"anonymous","since":1}]}"#,
        ] {
            assert!(List::parse(document.as_bytes()).is_err(), "{document}");
        }
    }

    #[test]
    fn a_held_set_stands_until_its_guard_drops() {
        let set = |name: &str| Refused::from_names([name.to_string()]);
        let _outer = hold(set("held-outer"));
        {
            let _inner = hold(set("held-inner"));
            assert!(of_tree().contains("held-inner"));
            assert!(!of_tree().contains("held-outer"));
        }
        assert!(of_tree().contains("held-outer"));
    }

    /// The only test of this binary that publishes: it adds one name no other test uses and takes only that one back.
    #[test]
    fn the_subject_rules_read_the_list_as_it_is_now() {
        let rules = crate::auth::SubjectRules::default();
        let name = "refused-by-the-live-rules-test";
        let judged = |mechanism: &str| rules.classify(name, mechanism, false);
        assert_eq!(judged("hs256"), None);
        publish(Refused::from_names(current().names().map(str::to_string).chain([name.to_string()])));
        for mechanism in ["hs256", "oidc", "trusted-header"] {
            assert_eq!(judged(mechanism), Some(crate::auth::SubjectRefusal::Refused), "{mechanism}");
        }
        publish(Refused::from_names(current().names().filter(|n| *n != name).map(str::to_string)));
        assert_eq!(judged("hs256"), None);
    }

    #[test]
    fn a_set_tells_what_a_newer_one_adds_and_removes() {
        let set = |names: &[&str]| Refused::from_names(names.iter().map(|n| n.to_string()));
        assert!(set(&[]).is_empty());
        assert!(set(&["sam"]).contains("sam"));
        assert!(!set(&["sam"]).contains("Sam"));
        assert_eq!(set(&["sam", "kim"]).changes_to(&set(&["kim", "lee", "ana"])), (2, 1));
        assert_eq!(set(&[]).changes_to(&set(&[])), (0, 0));
    }
}
