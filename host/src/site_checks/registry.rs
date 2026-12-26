//! The frozen list of site checks: what stops the host at startup, which addresses a rule covers, and in what order
//! (ADR-0221 D2, D3).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::{CheckFn, Hook, PrepareFn, Registered, Registration, Scope, SiteKind, Skip};
use crate::frames::site::{scopes_fit, CoveredScope, HookType, ScopeKind, SCOPES_HEAD_CAP};
use crate::registry::{join_verb_alias, split_segments};
use crate::wasm_exec::{
    is_addressable_object_path, is_verb_name, split_route, without_leading_slash, MAX_OBJECT_PATH_BYTES,
};

pub(crate) const MAX_REGISTRATIONS: usize = 256;
const MAX_REVISION_BYTES: usize = 128;
const MAX_CHECK_TIME_MS: u32 = 30_000;

/// How this server runs, which decides whether it can start with registrations.
#[derive(Clone, Copy)]
pub(crate) struct Served {
    pub(crate) process_isolation: bool,
}

/// A tree over path segments, so a lookup costs what the matching part of the called path does.
#[derive(Default)]
struct Node {
    below: HashMap<String, Node>,
    /// Indices into the list, in registration order.
    under: Vec<usize>,
    /// The same, by verb name.
    routes: HashMap<String, Vec<usize>>,
}

pub(crate) struct SiteRegistry {
    rules: Vec<Registration>,
    root: Node,
    /// What `HostBuilder::site_check_time_ms` gives the checks.
    extra: Duration,
    /// An isolation worker's copy: the hooks are in the parent.
    remote: bool,
}

/// What a worker's stand-in hook says, so that running one fails the call.
const NOT_HERE: &str = "no site hook runs in a worker";

/// What one covering rule does with a result.
pub(super) enum Stage<'a> {
    Check(&'a CheckFn),
    /// The predicate its preparation returned for this call.
    Predicate,
}

/// The rules that cover one call, in the order they apply.
pub(crate) struct Covering<'a> {
    /// With their place in the list, for the log.
    rules: Vec<(usize, &'a Registration)>,
    extra: Duration,
}

impl<'a> Covering<'a> {
    /// The extra time the site gives these rules.
    pub(crate) fn extra(&self) -> Duration {
        self.extra
    }

    /// What judges a result of `kind`, in order. `skip` names the way this result leaves, and leaves out the checks
    /// that skip it; a function's answer has none. A predicate judges that answer alone.
    pub(super) fn hooks<'s>(
        &'s self,
        kind: SiteKind,
        skip: Option<Skip>,
    ) -> impl Iterator<Item = (usize, &'a Registration, Stage<'a>)> + 's {
        self.rules.iter().filter_map(move |&(i, rule)| match &rule.hook {
            Registered::Check(hook) if skip.is_none_or(|s| !hook.skips.contains(&s)) => {
                Some((i, rule, Stage::Check(&hook.check)))
            }
            Registered::Prepare(_) if kind == SiteKind::Function => Some((i, rule, Stage::Predicate)),
            _ => None,
        })
    }

    /// The preparations, deepest first.
    pub(super) fn preparations<'s>(&'s self) -> impl Iterator<Item = (usize, &'a Registration, &'a PrepareFn)> + 's {
        self.rules.iter().filter_map(|&(i, rule)| match &rule.hook {
            Registered::Prepare(prepare) => Some((i, rule, prepare)),
            Registered::Check(_) => None,
        })
    }

    /// Whether a preparation covers the call.
    pub(crate) fn prepares(&self) -> bool {
        self.rules.iter().any(|(_, r)| matches!(r.hook, Registered::Prepare(_)))
    }

    #[cfg(test)]
    pub(crate) fn revisions(&self) -> Vec<&'a str> {
        self.rules.iter().map(|(_, r)| r.revision.as_str()).collect()
    }
}

impl Registration {
    /// What names this entry in a log line or a startup refusal, on one line whatever it holds.
    pub(super) fn name(&self, index: usize) -> String {
        let (hook, at) = self.label();
        let revision = crate::failure::log_safe(&self.revision);
        format!("site {hook} {index} ({at}, revision {revision})")
    }

    fn label(&self) -> (&'static str, String) {
        let hook = match self.hook {
            Registered::Check(_) => "check",
            Registered::Prepare(_) => "preparation",
        };
        let scope = if self.scope.subtree { "under" } else { "route" };
        let at = crate::failure::log_safe(&self.scope.at);
        // The refusal of an invisible character has to show which one it is and where.
        let shown = |c: char| if is_invisible(c) { c.escape_unicode().to_string() } else { c.to_string() };
        (hook, format!("{scope} \"{}\"", at.chars().map(shown).collect::<String>()))
    }
}

impl SiteRegistry {
    /// Everything about the list and the check time that does not depend on what the server serves.
    pub(crate) fn validate(list: &[Registration], time_ms: u32) -> Result<(), String> {
        check_time(time_ms)?;
        index(list).map(drop)
    }

    /// [`Self::build_timed`] with no extra time.
    #[cfg(test)]
    pub(crate) fn build(list: &[Registration], served: Served) -> Result<Option<Arc<Self>>, String> {
        Self::build_timed(list, served, 0)
    }

    /// The frozen registry, `None` for an empty list; `Err` is the one line the host refuses to start with.
    pub(crate) fn build_timed(
        list: &[Registration],
        served: Served,
        time_ms: u32,
    ) -> Result<Option<Arc<Self>>, String> {
        let extra = check_time(time_ms)?;
        let root = index(list)?;
        if list.is_empty() {
            return Ok(None);
        }
        let built = Self { rules: list.to_vec(), root, extra, remote: false };
        // A worker is handed the whole list with every call, so it is refused here and never cut.
        if served.process_isolation && !scopes_fit(&built.scopes()) {
            return Err(format!(
                "the scopes of the site checks take more than {SCOPES_HEAD_CAP} bytes under \
                 RESTACT_ISOLATION=process; register fewer or shorter scopes"
            ));
        }
        Ok(Some(Arc::new(built)))
    }

    /// The registry of a worker, from the list its parent told it: it knows what to ask about and holds no hook.
    /// An empty list is refused, since a parent that checks nothing sends an ordinary request.
    pub(crate) fn remote(scopes: &[CoveredScope], time_ms: u32) -> Result<Arc<Self>, String> {
        let extra = check_time(time_ms)?;
        if scopes.is_empty() {
            return Err("the server named no site check".to_string());
        }
        let list: Vec<_> = scopes
            .iter()
            .map(|told| {
                let scope = match told.scope {
                    ScopeKind::Under => Scope::under(told.at.clone()),
                    ScopeKind::Route => Scope::route(told.at.clone()),
                };
                let hook = match told.hook {
                    HookType::Check => Registered::Check(Hook {
                        check: Arc::new(|_| Err(NOT_HERE.to_string())),
                        skips: told.skip.clone(),
                    }),
                    HookType::Prepare => Registered::Prepare(Arc::new(|_| Err(NOT_HERE.to_string()))),
                };
                Registration { scope, revision: "parent".to_string(), hook }
            })
            .collect();
        let root = index(&list)?;
        Ok(Arc::new(Self { rules: list, root, extra, remote: true }))
    }

    /// Whether the hooks are in another process, which is asked for each verdict.
    pub(crate) fn is_remote(&self) -> bool {
        self.remote
    }

    /// The site's extra time, as the worker is told it.
    pub(crate) fn time_ms(&self) -> u32 {
        u32::try_from(self.extra.as_millis()).unwrap_or(MAX_CHECK_TIME_MS)
    }

    /// The list as a worker is told it, in registration order: enough to know whether to ask about a result.
    pub(crate) fn scopes(&self) -> Vec<CoveredScope> {
        self.rules
            .iter()
            .map(|rule| CoveredScope {
                scope: if rule.scope.subtree { ScopeKind::Under } else { ScopeKind::Route },
                at: rule.scope.at.clone(),
                hook: match rule.hook {
                    Registered::Check(_) => HookType::Check,
                    Registered::Prepare(_) => HookType::Prepare,
                },
                skip: match rule.hook {
                    Registered::Check(ref check) => check.skips.clone(),
                    Registered::Prepare(_) => Vec::new(),
                },
            })
            .collect()
    }

    /// The rules covering a call of `route`, `None` when there are none. `bare_read` is a `GET` of the object that an
    /// accessor answers: answered by `:list`, it is covered as a `:get` too.
    pub(crate) fn covering(&self, route: &str, bare_read: bool) -> Option<Covering<'_>> {
        // Split as the engine splits it. The alias was joined where the request named a route; a hook or a custom route
        // never joins, so a second join here would miss an object named `:x`.
        let (path, verb) = split_route(route);
        let matched = self.along(path);
        let read = (bare_read && verb == "list").then_some("get");
        let mut rules = Vec::new();
        for node in matched.iter().rev() {
            let mut routes: Vec<usize> = [Some(verb), read]
                .into_iter()
                .flatten()
                .filter_map(|v| node.routes.get(v))
                .flatten()
                .copied()
                .collect();
            routes.sort_unstable();
            rules.extend(routes.iter().chain(&node.under).filter_map(|&i| self.rules.get(i).map(|r| (i, r))));
        }
        (!rules.is_empty()).then_some(Covering { rules, extra: self.extra })
    }

    /// The rules of the `under` scopes that hold `path`: all that reaches what has no verb, such as a topic. A `:` in
    /// `path` is part of a segment.
    pub(super) fn covering_under(&self, path: &str) -> Option<Covering<'_>> {
        let matched = self.along(path);
        let under = matched.iter().rev().flat_map(|node| &node.under);
        let rules: Vec<_> = under.filter_map(|&i| self.rules.get(i).map(|r| (i, r))).collect();
        (!rules.is_empty()).then_some(Covering { rules, extra: self.extra })
    }

    /// The nodes of the tree that `path` passes, the root first.
    fn along(&self, path: &str) -> Vec<&Node> {
        let mut node = &self.root;
        let mut matched = vec![node];
        for segment in split_segments(path) {
            let Some(next) = node.below.get(segment) else { break };
            node = next;
            matched.push(node);
        }
        matched
    }

    /// Whether a listing under `prefix` can hold a value that a rule covers: an `under` scope or a `:get` route on
    /// the way to the prefix or below it, whatever a check skips.
    pub(crate) fn reaches_listing(&self, prefix: &str) -> bool {
        fn here(node: &Node) -> bool {
            !node.under.is_empty() || node.routes.contains_key("get")
        }
        fn below(node: &Node) -> bool {
            here(node) || node.below.values().any(below)
        }
        let mut node = &self.root;
        for segment in split_segments(prefix) {
            if here(node) {
                return true;
            }
            let Some(next) = node.below.get(segment) else { return false };
            node = next;
        }
        below(node)
    }

    /// Whether a shared cache must not keep a response for the object `path`: an `under` scope reaches it, or a
    /// route on one of `accessors`, the verb names its method would use.
    pub(crate) fn marks_private(&self, path: &str, accessors: &[&str]) -> bool {
        let mut node = &self.root;
        let mut segments = split_segments(path).into_iter();
        loop {
            if !node.under.is_empty() || accessors.iter().any(|v| node.routes.contains_key(*v)) {
                return true;
            }
            let Some(next) = segments.next().and_then(|s| node.below.get(s)) else { return false };
            node = next;
        }
    }
}

/// The extra time of `time_ms`; a value out of range refuses the start, with or without registrations.
fn check_time(time_ms: u32) -> Result<Duration, String> {
    if time_ms > MAX_CHECK_TIME_MS {
        return Err(format!("site_check_time_ms takes 0 to {MAX_CHECK_TIME_MS} milliseconds, got {time_ms}"));
    }
    Ok(Duration::from_millis(time_ms.into()))
}

/// Validate each entry and file it under the address it names.
fn index(list: &[Registration]) -> Result<Node, String> {
    if list.len() > MAX_REGISTRATIONS {
        return Err(format!(
            "at most {MAX_REGISTRATIONS} site checks and preparations may be registered, got {}",
            list.len()
        ));
    }
    let mut root = Node::default();
    for (i, rule) in list.iter().enumerate() {
        let (segments, verb) = address(&rule.scope).map_err(|why| refusal(i, rule, why))?;
        let revision = rule.revision.as_bytes();
        if revision.is_empty() || revision.len() > MAX_REVISION_BYTES || !revision.iter().all(u8::is_ascii_graphic) {
            let why = format!("the revision must be 1 to {MAX_REVISION_BYTES} visible ASCII characters");
            return Err(refusal(i, rule, &why));
        }
        let mut node = &mut root;
        for segment in segments {
            node = node.below.entry(segment).or_default();
        }
        let Some(verb) = verb else {
            node.under.push(i);
            continue;
        };
        let at = node.routes.entry(verb).or_default();
        if matches!(rule.hook, Registered::Prepare(_))
            && at.iter().any(|&j| list.get(j).is_some_and(|r| matches!(r.hook, Registered::Prepare(_))))
        {
            return Err(refusal(i, rule, "a second preparation for this route"));
        }
        at.push(i);
    }
    Ok(root)
}

/// The path segments a scope names and, for a route, its verb. A spelling that no request reaches as written is
/// refused: the rule would cover nothing.
fn address(scope: &Scope) -> Result<(Vec<String>, Option<String>), &'static str> {
    if scope.subtree {
        if scope.at == "/" {
            return Ok((Vec::new(), None));
        }
        return Ok((segments(without_leading_slash(&scope.at))?, None));
    }
    // `a/:v` is the route `a:v`, joined exactly as a request's is.
    let route = join_verb_alias(without_leading_slash(&scope.at));
    let Some((path, verb)) = route.rsplit_once(':') else {
        return Err("a route is path:verb");
    };
    if !is_verb_name(verb) {
        return Err("the verb name must match [a-z][a-zA-Z0-9]*; a verb named otherwise is covered by Scope::under");
    }
    let path = if path.is_empty() { Vec::new() } else { segments(path)? };
    Ok((path, Some(verb.to_string())))
}

/// Whether Unicode 17.0 says to draw `c` as nothing (`Default_Ignorable_Code_Point`), apart from the format characters,
/// which `is_format_char` has, and the variation selectors, which ordinary emoji hold.
fn is_undrawn(c: char) -> bool {
    matches!(c as u32,
        0x034F | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x2065 | 0x3164 | 0xFFA0 | 0xFFF0..=0xFFF8
        | 0xE0000 | 0xE0002..=0xE001F | 0xE0080..=0xE00FF | 0xE01F0..=0xE0FFF)
}

fn is_invisible(c: char) -> bool {
    crate::auth::is_format_char(c) || is_undrawn(c) || (c.is_whitespace() && c != ' ')
}

fn segments(path: &str) -> Result<Vec<String>, &'static str> {
    if path.len() > MAX_OBJECT_PATH_BYTES {
        return Err("the path is longer than an object path may be");
    }
    if path.contains(':') {
        return Err(
            "a path holds no ':', and a route names one verb; cover such an address with Scope::under a parent",
        );
    }
    if path.chars().any(char::is_control) {
        return Err("the path holds a control character");
    }
    if path.contains(['\\', '?', '#']) {
        return Err("the path holds '\\', '?' or '#'");
    }
    if path.contains(['*', '{', '}']) {
        return Err("a scope is one concrete address, not a pattern");
    }
    if path.as_bytes().windows(3).any(|w| matches!(w, [b'%', a, b] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())) {
        return Err("the path holds a percent escape; write the decoded character");
    }
    if !is_addressable_object_path(path) {
        return Err("the path is empty, or has an empty, '.', '..' or '@' segment");
    }
    let segments = split_segments(path);
    if segments.iter().any(|s| s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace)) {
        return Err("a path segment starts or ends with a space");
    }
    // Pasted text can carry them unseen, and the rule would then cover another address than the one it shows.
    if path.chars().any(is_invisible) {
        return Err("the path holds an invisible character");
    }
    Ok(segments.into_iter().map(String::from).collect())
}

/// One line naming the entry, whatever it holds.
fn refusal(i: usize, rule: &Registration, why: &str) -> String {
    let (hook, at) = rule.label();
    format!("site {hook} {i} ({at}): {why}")
}
