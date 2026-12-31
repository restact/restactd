//! An operator can refuse a subject (ADR-0225): no credential signs them in and no code starts on their authority.
//! A path that builds a principal without asking the refusal would be a silent hole, so every place in `src` outside
//! test code that builds one, or that reads whether a grant is live, is listed here as one that must ask or one that
//! gives no authority. A new place fails until it is classified; an entry that matches nothing fails until it goes.
//!
//! The scan reads names, not types. It does not see a `Principal` made by `Default::default()` or by
//! deserialization, one built inside a macro's expansion from other tokens, or a grant judged by its fields.

use std::ops::Range;
use std::path::Path;

use crate::reset_read_sites::{body_open, functions, group_end, ident, sources};

/// What a place does with the principal or the grant.
enum Class {
    /// A refused subject must not pass: the refusal is to be asked in each of these functions (`file::function`).
    Asks(&'static [&'static str]),
    /// Nobody signs in here and no code starts on the principal's authority.
    NoAuthority,
}
use Class::{Asks, NoAuthority};

/// One reviewed function, with the number of times it holds each token.
struct Place {
    file: &'static str,
    function: &'static str,
    holds: &'static [(&'static str, usize)],
    class: Class,
    why: &'static str,
}

/// Functions that return a principal nobody has asked the refusal about, or the claims of one. Each use is a place.
const UNASKED: &[&str] = &[
    "authenticate",
    "authenticate_bearer",
    "is_verified_delegated",
    "principal_from_claims",
    "principal_from_trusted_headers",
    "registrant",
    "registrant_principal",
    "sub_token_principal",
    "verify_async",
    "verify_cached",
    "verify_hs256",
    "verify_with",
    "verify_with_jwk",
    "who",
];

/// Functions that return a principal and are, or end in, a place that must ask. Their uses are not scanned.
const ASKED: &[&str] = &[
    "admitted",
    "authenticate_in_span",
    "authenticate_request",
    "authenticate_request_inner",
    "delegated_principal",
    "gate",
    "reserve_subject",
];

/// Reads of a grant, and of whether it is live.
const GRANT_READS: &[&str] = &[
    ".grant",
    "binding_grants",
    "binds_its_actor",
    "consume_client_code",
    "exchanged_grants_for_actor",
    "grant_state",
    "grant_state_and_actor",
    "grants_for_actor",
    "grants_of_subject",
    "is_live",
    "paused",
];

const CHAIN: &[&str] = &["edge_auth.rs::reserve_subject"];
const DELEGATED: &[&str] = &["edge_auth.rs::delegated_principal"];
const GRANT_STATE: &[&str] = &["delegation.rs::grant_state_and_actor"];
/// The three starts of code on an owner's authority.
const OWNER: &[&str] = &["registrations.rs::fire", "wasm_exec.rs::fire_hook", "wasm_exec.rs::invoke_core_resolved"];

const BUILDER: &str = "builds the principal for its callers, and each call is a place of its own";
const OIDC_STEP: &str = "a step of the OIDC verification, whose result the identity chain passes on";
const ANONYMOUS: &str = "the anonymous principal, which no list can name";
const SEEDER: &str = "startup seeding: no subject, no caller and no code";
const BUDGET: &str =
    "reads or writes an `llm` budget row as the budget's owner: no code runs and the owner gets nothing";
const WEBHOOK_KEY: &str =
    "checks the owner's right to the webhook's key; the verb it admits is run by `invoke_core_resolved`, which asks";
const BINDS: &str = "a live grant takes rights from its actor here, so a refused one still counts";
const OWN_GRANTS: &str = "finds the signed-in caller's own grants, to list or revoke them";
const SITE_CHECK: &str =
    "tells the server's own checks who a worker's call runs as; `fire_hook` starts a hook, and asks";
const STORED: &str = "a store write or count: it returns no principal, and its callers decide who may ask for it";

const PLACES: &[Place] = &[
    // ---- signing in
    Place {
        file: "auth.rs",
        function: "anonymous",
        holds: &[("Principal::default", 1)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
    Place {
        file: "auth.rs",
        function: "seeder",
        holds: &[("Principal {", 1), ("Principal::anonymous", 1)],
        class: NoAuthority,
        why: SEEDER,
    },
    Place {
        file: "auth.rs",
        function: "principal_from_trusted_headers",
        holds: &[("Principal {", 1)],
        class: Asks(CHAIN),
        why: BUILDER,
    },
    Place {
        file: "auth.rs",
        function: "authenticate",
        holds: &[("authenticate_bearer", 1)],
        class: NoAuthority,
        why: "its one caller, `null_origin_allowed`, decides only whether a browser page may read the answer",
    },
    Place {
        file: "auth.rs",
        function: "authenticate_bearer",
        holds: &[("Principal {", 1), ("Principal::anonymous", 1), ("sub_token_principal", 1), ("verify_hs256", 1)],
        class: Asks(&["edge_auth.rs::reserve_subject", "edge_auth.rs::delegated_principal"]),
        why: "builds the principal, or returns the claims that name the grant, for its callers",
    },
    Place {
        file: "auth.rs",
        function: "sub_token_principal",
        holds: &[("Principal {", 1)],
        class: Asks(CHAIN),
        why: BUILDER,
    },
    Place {
        file: "auth.rs",
        function: "is_verified_delegated",
        holds: &[("verify_hs256", 1)],
        class: NoAuthority,
        why: "says only that a token is a delegated one",
    },
    Place {
        file: "oidc.rs",
        function: "principal_from_claims",
        holds: &[("Principal {", 1)],
        class: Asks(CHAIN),
        why: OIDC_STEP,
    },
    Place {
        file: "oidc.rs",
        function: "verify_with_jwk",
        holds: &[("principal_from_claims", 1)],
        class: Asks(CHAIN),
        why: OIDC_STEP,
    },
    Place {
        file: "oidc.rs",
        function: "verify_with",
        holds: &[("verify_with_jwk", 1)],
        class: Asks(CHAIN),
        why: OIDC_STEP,
    },
    Place {
        file: "oidc.rs",
        function: "verify_async",
        holds: &[("verify_with_jwk", 1)],
        class: Asks(CHAIN),
        why: OIDC_STEP,
    },
    Place {
        file: "oidc.rs",
        function: "verify_cached",
        holds: &[("verify_with", 1)],
        class: Asks(&["edge_auth.rs::budget_class_subject"]),
        why: OIDC_STEP,
    },
    Place {
        file: "edge_auth.rs",
        function: "authenticate_request_inner",
        holds: &[("authenticate_bearer", 1), ("principal_from_trusted_headers", 1), ("verify_async", 1)],
        class: Asks(&["edge_auth.rs::reserve_subject", "edge_auth.rs::delegated_principal"]),
        why: "the identity chain of every route, `/mcp` and an embedder's routes included",
    },
    Place {
        file: "edge_auth.rs",
        function: "delegated_principal",
        holds: &[(".grant", 1), ("Principal {", 1), ("binds_its_actor", 1)],
        class: Asks(DELEGATED),
        why: "signs in the grant's subject for its actor, so either one refused ends it",
    },
    Place {
        file: "edge_auth.rs",
        function: "budget_class",
        holds: &[("authenticate_bearer", 1), ("principal_from_trusted_headers", 1), ("verify_cached", 1)],
        class: Asks(&["edge_auth.rs::budget_class_subject", "edge_auth.rs::budget_class_delegated"]),
        why: "a request the identity chain refuses counts in the anonymous shares (ADR-0170)",
    },
    Place {
        file: "sub_tokens.rs",
        function: "null_origin_allowed",
        holds: &[("authenticate", 1), ("principal_from_trusted_headers", 1)],
        class: NoAuthority,
        why: "decides only whether a browser page may read the answer; the request signs in through the identity chain",
    },
    Place {
        file: "worker.rs",
        function: "run_worker",
        holds: &[("Principal {", 1)],
        class: Asks(&["edge_auth.rs::reserve_subject", "edge_auth.rs::delegated_principal", "registrations.rs::fire"]),
        why: "rebuilds the principal the parent sent, which the parent signed in or fired for",
    },
    // ---- grants
    Place {
        file: "delegation.rs",
        function: "grant_state_and_actor",
        holds: &[(".grant", 1), ("binds_its_actor", 1)],
        class: Asks(GRANT_STATE),
        why: "the one reading of a grant that installed work follows",
    },
    Place {
        file: "delegation.rs",
        function: "grant_state",
        holds: &[("grant_state_and_actor", 1)],
        class: Asks(GRANT_STATE),
        why: "passes the state on",
    },
    Place {
        file: "delegation.rs",
        function: "paused",
        holds: &[("grant_state", 1)],
        class: Asks(GRANT_STATE),
        why: "passes the state on",
    },
    Place {
        file: "grants.rs",
        function: "classify_bearer",
        holds: &[("is_verified_delegated", 1)],
        class: NoAuthority,
        why: "a delegated token is refused here whoever it names; any other bearer goes through the identity chain",
    },
    Place {
        file: "grants.rs",
        function: "exchange",
        holds: &[(".grant", 1), ("is_live", 1)],
        class: Asks(&["grants.rs::exchange"]),
        why: "issues a delegated token, and an actor's secret signs nobody in through the identity chain",
    },
    Place {
        file: "grants.rs",
        function: "redeem",
        holds: &[("consume_client_code", 1), ("is_live", 1)],
        class: Asks(&["grants.rs::redeem"]),
        why: "issues a client's secret with no sign-in",
    },
    Place {
        file: "grants.rs",
        function: "binding_grants",
        holds: &[("binds_its_actor", 1), ("exchanged_grants_for_actor", 1)],
        class: NoAuthority,
        why: BINDS,
    },
    Place { file: "grants.rs", function: "gate", holds: &[("binding_grants", 1)], class: NoAuthority, why: BINDS },
    Place {
        file: "sub_tokens.rs",
        function: "mint_sub_token",
        holds: &[("binding_grants", 1)],
        class: NoAuthority,
        why: BINDS,
    },
    Place {
        file: "grants.rs",
        function: "list_grants",
        holds: &[("grants_of_subject", 1), ("is_live", 1)],
        class: NoAuthority,
        why: OWN_GRANTS,
    },
    Place {
        file: "grants.rs",
        function: "own_live",
        holds: &[("grants_of_subject", 1), ("is_live", 1)],
        class: NoAuthority,
        why: OWN_GRANTS,
    },
    Place {
        file: "store.rs",
        function: "binds_its_actor",
        holds: &[("is_live", 1)],
        class: NoAuthority,
        why: "the stored fact alone: `binding_grants` needs it for a refused grant too, so it must not ask",
    },
    Place {
        file: "store.rs",
        function: "exchanged_grants_for_actor",
        holds: &[("grants_for_actor", 1)],
        class: NoAuthority,
        why: BINDS,
    },
    Place { file: "store.rs", function: "apply_exchange", holds: &[("is_live", 1)], class: NoAuthority, why: STORED },
    Place {
        file: "store.rs",
        function: "apply_initial_secret",
        holds: &[("is_live", 1)],
        class: NoAuthority,
        why: STORED,
    },
    Place {
        file: "store.rs",
        function: "create_grant_record",
        holds: &[("is_live", 2)],
        class: NoAuthority,
        why: STORED,
    },
    Place {
        file: "store.rs",
        function: "patch_grant_fields",
        holds: &[("is_live", 2)],
        class: NoAuthority,
        why: STORED,
    },
    Place {
        file: "pg/store.rs",
        function: "patch_grant_fields",
        holds: &[("is_live", 1)],
        class: NoAuthority,
        why: STORED,
    },
    // ---- an owner's authority with no request from them
    Place {
        file: "wasm_exec.rs",
        function: "registrant_principal",
        holds: &[("Principal {", 1), ("Principal::anonymous", 1)],
        class: Asks(OWNER),
        why: BUILDER,
    },
    Place {
        file: "registrations.rs",
        function: "fire",
        holds: &[("grant_state_and_actor", 1), ("registrant_principal", 1)],
        class: Asks(&["registrations.rs::fire", "delegation.rs::grant_state_and_actor"]),
        why: "runs a schedule's or subscription's target as its registrant",
    },
    Place {
        file: "wasm_exec.rs",
        function: "fire_hook",
        holds: &[("paused", 1), ("registrant_principal", 2)],
        class: Asks(&["wasm_exec.rs::fire_hook", "delegation.rs::grant_state_and_actor"]),
        why: "runs a lifecycle hook as its registrant",
    },
    Place {
        file: "wasm_exec.rs",
        function: "invoke_core_resolved",
        holds: &[("paused", 1), ("registrant_principal", 1)],
        class: Asks(&["wasm_exec.rs::invoke_core_resolved", "delegation.rs::grant_state_and_actor"]),
        why: "switches a `runs_as=owner` verb to its owner, however it was called",
    },
    Place {
        file: "registrations.rs",
        function: "delivery_gate_refusal",
        holds: &[("registrant_principal", 1)],
        class: Asks(&["registrations.rs::fire"]),
        why: "checks that the registrant may read an event; what it lets through is run by `fire`",
    },
    Place {
        file: "registrations.rs",
        function: "create_registration",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: "checks a new registration against what its signed-in owner may do; it starts nothing",
    },
    Place {
        file: "registrations.rs",
        function: "reserve_room",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: "takes the owner's label, to share the firing queue",
    },
    Place {
        file: "http_verb/webhook/verify.rs",
        function: "check_reference",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: WEBHOOK_KEY,
    },
    Place {
        file: "http_verb/webhook/verify.rs",
        function: "ask_key",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: WEBHOOK_KEY,
    },
    Place {
        file: "secret_lookup.rs",
        function: "<no function>",
        holds: &[("an alias of Principal", 1)],
        class: NoAuthority,
        why: "the type of a function that takes a principal",
    },
    Place {
        file: "budget.rs",
        function: "resolve_budget",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: BUDGET,
    },
    Place {
        file: "budget.rs",
        function: "reserve",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: BUDGET,
    },
    Place {
        file: "budget.rs",
        function: "reconcile",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: BUDGET,
    },
    Place {
        file: "budget.rs",
        function: "release",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: BUDGET,
    },
    Place {
        file: "site_checks/parent.rs",
        function: "registrant",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: SITE_CHECK,
    },
    Place {
        file: "site_checks/parent.rs",
        function: "who",
        holds: &[("registrant", 1)],
        class: NoAuthority,
        why: SITE_CHECK,
    },
    Place {
        file: "site_checks/parent.rs",
        function: "judge",
        holds: &[("who", 1)],
        class: NoAuthority,
        why: SITE_CHECK,
    },
    Place {
        file: "site_checks/parent.rs",
        function: "prepare",
        holds: &[("who", 1)],
        class: NoAuthority,
        why: SITE_CHECK,
    },
    Place {
        file: "wasm_exec/data.rs",
        function: "hook_reader_gap",
        holds: &[("registrant_principal", 1)],
        class: NoAuthority,
        why: "asks whether a hook's owner could read an object, for a deploy warning; it starts nothing",
    },
    // ---- nobody
    Place {
        file: "ancestry_audit.rs",
        function: "audit",
        holds: &[("Principal {", 1), ("Principal::default", 1)],
        class: NoAuthority,
        why: "compares a stored owner with the operator matchers, for a report",
    },
    Place {
        file: "bootstrap.rs",
        function: "ensure_backing_object",
        holds: &[("Principal::seeder", 1)],
        class: NoAuthority,
        why: SEEDER,
    },
    Place {
        file: "demo.rs",
        function: "configure_host",
        holds: &[("Principal::anonymous", 1)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
    Place {
        file: "invoke.rs",
        function: "invoke_http_action",
        holds: &[("Principal::anonymous", 1)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
    Place {
        file: "seed.rs",
        function: "plan_object",
        holds: &[("Principal::anonymous", 1)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
    Place {
        file: "seed.rs",
        function: "check_owner",
        holds: &[("Principal::anonymous", 1)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
    Place {
        file: "seed.rs",
        function: "apply_verb",
        holds: &[("Principal::seeder", 1)],
        class: NoAuthority,
        why: SEEDER,
    },
    Place {
        file: "seed.rs",
        function: "apply_object",
        holds: &[("Principal::seeder", 1)],
        class: NoAuthority,
        why: SEEDER,
    },
    Place {
        file: "wasm_exec/deploy.rs",
        function: "run_runtime",
        holds: &[("Principal::anonymous", 2)],
        class: NoAuthority,
        why: ANONYMOUS,
    },
];

/// What a function that asks holds, and how often at least. Every function an [`Asks`] entry names is here, and so are
/// those that carry the set to where it is asked.
const QUESTIONS: &[(&str, &str, usize)] = &[
    ("auth.rs::classify", "refused_subjects::current().contains(sub)", 1),
    ("edge_auth.rs::reserve_subject", ".classify(", 1),
    ("edge_auth.rs::budget_class_subject", ".classify(", 1),
    ("edge_auth.rs::delegated_principal", "refused.contains(", 2),
    ("edge_auth.rs::budget_class_delegated", "refused.contains(", 2),
    ("grants.rs::exchange", "refused.contains(", 2),
    ("grants.rs::redeem", "refused.contains(", 2),
    ("delegation.rs::grant_state_and_actor", "refused.contains(", 2),
    ("registrations.rs::fire", "list.contains(&owner)", 2),
    ("wasm_exec.rs::fire_hook", "refused.contains(", 1),
    ("wasm_exec.rs::invoke_core_resolved", "refused_subjects::of_tree().contains(", 1),
    // An open stream.
    ("sse.rs::sse_subscribe", "opener_refused(crate::refused_subjects::changes()", 1),
    ("sse.rs::opener_refused", "set.contains(", 1),
    // One set for a call tree, and the parent's for a worker.
    ("wasm_exec.rs::run_tree", "refused_subjects::hold(", 1),
    ("process_exec.rs::wire_request", "refused_subjects::of_tree()", 1),
    ("worker.rs::run_worker", "refused_subjects::hold(", 1),
];

/// The questions `files` no longer hold, and the asking functions with none written down.
fn unasked(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (place, question, least) in QUESTIONS {
        let held = place.split_once("::").map_or(0, |(file, function)| {
            files
                .iter()
                .filter(|(f, _)| f == file)
                .flat_map(|(_, code)| {
                    // Without layout, so a line `rustfmt` wraps reads as one.
                    functions(code)
                        .into_iter()
                        .filter(|(name, _)| *name == function)
                        .map(|(_, body)| squeezed(&code[body]).matches(&squeezed(question)).count())
                })
                .max()
                .unwrap_or(0)
        });
        if held < *least {
            out.push(format!("`{place}` is to ask with `{question}` {least} time(s), {held} found"));
        }
    }
    for p in PLACES {
        let Asks(places) = p.class else { continue };
        for place in places {
            if !QUESTIONS.iter().any(|(q, _, _)| q == place) {
                out.push(format!("`{place}` is to ask, and how it asks is not written down"));
            }
        }
    }
    out
}

/// `code` without its whitespace.
fn squeezed(code: &str) -> String {
    code.split_whitespace().collect()
}

/// One use of a token.
struct Site {
    file: String,
    function: String,
    token: String,
    line: usize,
}

/// The offsets of `word` in `code` as a whole word.
fn words<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    code.match_indices(word)
        .map(|(i, _)| i)
        .filter(move |&i| !code[..i].ends_with(ident) && !code[i + word.len()..].starts_with(ident))
}

/// The `use` and `type` items of `code`, where a name is imported or renamed.
fn naming_items(code: &str) -> Vec<Range<usize>> {
    ["use", "type"]
        .iter()
        .flat_map(|kw| words(code, kw))
        .map(|at| at..code[at..].find(';').map_or(code.len(), |i| at + i))
        .collect()
}

/// The bodies of the `kw` items whose header, up to the brace, passes `keep`.
fn bodies(code: &str, kw: &str, keep: impl Fn(&str) -> bool) -> Vec<Range<usize>> {
    words(code, kw)
        .filter_map(|at| {
            body_open(code, at).filter(|open| keep(&code[at..*open])).map(|open| open..group_end(code, open))
        })
        .collect()
}

/// The identifier `code` starts with.
fn leading_ident(code: &str) -> &str {
    &code[..code.find(|c: char| !ident(c)).unwrap_or(code.len())]
}

/// `before` without the path (`crate::auth::`) that ends it, and that path's last segment.
fn split_path(before: &str) -> (&str, &str) {
    let (mut rest, mut last) = (before, "");
    while let Some(r) = rest.strip_suffix("::") {
        let head = r.trim_end_matches(ident);
        if last.is_empty() {
            last = &r[head.len()..];
        }
        rest = head;
    }
    (rest, last)
}

/// Whether the text before a type name says that a body or an item follows it, not a struct literal.
fn names_a_type(before: &str) -> bool {
    let mut b = before.trim_end();
    loop {
        let t = b.strip_suffix("mut").unwrap_or(b).trim_end();
        // A lifetime: `&'a`.
        let name = t.trim_end_matches(ident);
        let t = name.strip_suffix('\'').unwrap_or(t).trim_end();
        let t = t.strip_suffix('&').unwrap_or(t).trim_end();
        if t == b {
            break;
        }
        b = t;
    }
    b.ends_with("->")
        || ["struct", "impl", "for"].iter().any(|k| b.ends_with(k) && !b[..b.len() - k.len()].ends_with(ident))
}

/// What the type name `name` at `at` builds: a literal, an associated function's result, or nothing.
fn built(code: &str, at: usize, name: &str) -> Option<String> {
    let (before, qualifier) = split_path(&code[..at]);
    // `GrantActor::Principal` is a variant of another type.
    if qualifier.starts_with(char::is_uppercase) {
        return None;
    }
    let after = code[at + name.len()..].trim_start();
    if after.starts_with('{') {
        return (!names_a_type(before)).then(|| "Principal {".to_string());
    }
    let called = after.strip_prefix('>').unwrap_or(after).trim_start().strip_prefix("::")?;
    let called = leading_ident(called.trim_start());
    called.starts_with(char::is_lowercase).then(|| format!("Principal::{called}"))
}

/// Every place of `code` that builds a principal, uses a function of [`UNASKED`] or reads a grant.
fn tokens(code: &str) -> Vec<(usize, String)> {
    let naming = naming_items(code);
    let named = |at: usize| naming.iter().any(|r| r.contains(&at));
    let mut out = Vec::new();
    let enums = bodies(code, "enum", |_| true);
    for at in words(code, "Principal") {
        if named(at) {
            // An alias would hide every later use of the type.
            let renamed = code[at + "Principal".len()..].trim_start().starts_with("as ");
            let item = naming.iter().filter(|r| r.contains(&at)).any(|r| code[r.clone()].starts_with("type"));
            if renamed || item {
                out.push((at, "an alias of Principal".to_string()));
            }
        } else if !enums.iter().any(|r| r.contains(&at)) {
            out.extend(built(code, at, "Principal").map(|t| (at, t)));
        }
    }
    let own = |header: &str| header.trim_end().ends_with("Principal");
    for r in bodies(code, "impl", own) {
        out.extend(
            words(code, "Self").filter(|at| r.contains(at)).filter_map(|at| Some((at, built(code, at, "Self")?))),
        );
    }
    for name in UNASKED.iter().chain(GRANT_READS) {
        let bare = name.trim_start_matches('.');
        for at in words(code, bare) {
            let after = code[at + bare.len()..].trim_start();
            let defined = code[..at].trim_end().ends_with("fn");
            let method = code[..at].trim_end().ends_with('.');
            // A name of one word is a field or a variable elsewhere, so it counts only as a call.
            let used = after.starts_with('(') || (bare.contains('_') && !named(at));
            let renamed = named(at) && after.starts_with("as ");
            if !defined && (used || renamed) && (method || !name.starts_with('.')) {
                out.push((at, (*name).to_string()));
            }
        }
    }
    out.extend(code.match_indices(".subject = ").map(|(at, _)| (at, ".subject =".to_string())));
    out
}

/// The sites of `files`. A function that only passes a call on under the same name is no site.
fn sites(files: &[(String, String)]) -> Vec<Site> {
    let mut out = Vec::new();
    for (file, code) in files {
        let fns = functions(code);
        for (at, token) in tokens(code) {
            let inner = fns.iter().filter(|(_, r)| r.contains(&at)).min_by_key(|(_, r)| r.len());
            let function = inner.map_or("<no function>", |(n, _)| *n);
            if function != token.trim_start_matches('.') {
                let line = code[..at].matches('\n').count() + 1;
                out.push(Site { file: file.clone(), function: function.to_string(), token, line });
            }
        }
    }
    out
}

/// The places not listed, and those that hold a token more often than their entry says.
fn unlisted(files: &[(String, String)]) -> Vec<String> {
    let all = sites(files);
    let same = |a: &Site, b: &Site| a.file == b.file && a.function == b.function && a.token == b.token;
    all.iter()
        .filter_map(|s| {
            let listed = PLACES
                .iter()
                .filter(|p| p.file == s.file && p.function == s.function)
                .flat_map(|p| p.holds)
                .find(|(t, _)| *t == s.token)
                .map_or(0, |(_, n)| *n);
            let found = all.iter().filter(|o| same(s, o)).count();
            (found > listed).then(|| {
                format!(
                    "{}:{}: `{}` holds `{}` ({found} found, {listed} listed): does it ask the refusal of a subject?",
                    s.file, s.line, s.function, s.token
                )
            })
        })
        .collect()
}

/// The entries that say more than `files` hold, and the asking functions that do not exist.
fn stale(files: &[(String, String)]) -> Vec<String> {
    let all = sites(files);
    let mut out = Vec::new();
    for p in PLACES {
        for (token, listed) in p.holds {
            let found =
                all.iter().filter(|s| s.file == p.file && s.function == p.function && s.token == *token).count();
            if found < *listed {
                out.push(format!(
                    "{}: the entry for `{}` lists `{token}` {listed} time(s), {found} found ({}): correct or remove it",
                    p.file, p.function, p.why
                ));
            }
        }
        let Asks(places) = p.class else { continue };
        for place in places {
            let exists = place.split_once("::").is_some_and(|(file, function)| {
                files.iter().any(|(f, code)| f == file && functions(code).iter().any(|(n, _)| *n == function))
            });
            if !exists {
                out.push(format!(
                    "{}: `{}` is to be asked about in `{place}`, which does not exist",
                    p.file, p.function
                ));
            }
        }
    }
    out
}

/// The functions that return a `Principal` by value and are in neither list.
fn unknown_constructors(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (file, code) in files {
        for at in words(code, "fn") {
            let rest = code[at + 2..].trim_start();
            let name = leading_ident(rest);
            let end = body_open(code, at).unwrap_or_else(|| code[at..].find(';').map_or(code.len(), |i| at + i));
            let Some((_, returned)) = code[at..end].rsplit_once("->") else { continue };
            let by_value = words(returned, "Principal").any(|i| {
                // Behind a borrow, `&Arc<Principal>` included, the principal exists already.
                let since = returned[..i].rsplit_once('&').map(|(_, s)| s);
                !since.is_some_and(|s| s.chars().all(|c| ident(c) || ":<' ".contains(c)))
            });
            if !name.is_empty() && by_value && !UNASKED.contains(&name) && !ASKED.contains(&name) {
                let line = code[..at].matches('\n').count() + 1;
                out.push(format!("{file}:{line}: `{name}` returns a `Principal`: list it in `UNASKED` or `ASKED`"));
            }
        }
    }
    out
}

fn src() -> Vec<(String, String)> {
    sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
}

#[test]
fn every_place_that_builds_a_principal_or_reads_a_live_grant_is_classified() {
    let files = src();
    let mut problems = unlisted(&files);
    problems.extend(stale(&files));
    problems.extend(unknown_constructors(&files));
    problems.extend(unasked(&files));
    assert!(problems.is_empty(), "{} problem(s):\n{}", problems.len(), problems.join("\n"));
}

// ---- the guard fails on what it is for -----------------------------------------------------------

/// The tokens found in a file that holds exactly `code`.
fn found(code: &str) -> Vec<String> {
    let files = [("new/place.rs".to_string(), code.to_string())];
    let sites = sites(&files);
    assert_eq!(unlisted(&files).len(), sites.len(), "every site of a file with no entry is unlisted");
    sites.into_iter().map(|s| s.token).collect()
}

#[test]
fn a_new_place_fails_in_every_spelling() {
    for (code, token) in [
        ("fn f() { g(Principal { subject: s, ..p }) }", "Principal {"),
        ("fn f() { g(&Principal { subject: s, ..p }) }", "Principal {"),
        ("fn f() { g(crate::auth::Principal { subject: s }) }", "Principal {"),
        ("fn f() { let p = Principal::default(); }", "Principal::default"),
        ("fn f() { let p = <Principal>::default(); }", "Principal::default"),
        ("fn f() { let p = Principal::for_owner(o); }", "Principal::for_owner"),
        ("impl Principal { fn f() -> Self { Self { subject: s } } }", "Principal {"),
        ("fn f() { let p = registrant_principal(&o); }", "registrant_principal"),
        ("fn f() { let p = owners.map(registrant_principal); }", "registrant_principal"),
        ("use crate::wasm_exec::registrant_principal as rp;", "registrant_principal"),
        ("use crate::auth::{Principal as Who, X};", "an alias of Principal"),
        ("type Who = crate::auth::Principal;", "an alias of Principal"),
        ("fn f() { let p = auth::authenticate(t, s, n, m); }", "authenticate"),
        ("fn f() { p.subject = Some(o); }", ".subject ="),
        ("fn f() { let g = st.store.grant(&id); }", ".grant"),
        ("fn f() { if g.is_live(now) {} }", "is_live"),
    ] {
        assert_eq!(found(code), [token], "{code}");
    }
}

#[test]
fn a_place_that_builds_nothing_passes() {
    for code in [
        "fn f(p: &Principal) -> &Principal { p }",
        "fn f<'a>(p: &'a Principal) -> &'a Principal { p }",
        "impl Principal { fn label(&self) -> &str { s } }",
        "pub struct Principal { subject: S }",
        "fn f() { GrantActor::Principal { sub } }",
        "enum GrantActor { Principal { sub: String } }",
        "use crate::auth::Principal;\nuse crate::wasm_exec::registrant_principal;",
        "fn f() { if dv.paused { g(grant(a)) } }",
    ] {
        assert_eq!(found(code), [""; 0], "{code}");
    }
}

#[test]
fn one_more_use_in_a_listed_function_fails() {
    let mut files = src();
    let fire = files.iter_mut().find(|(f, _)| f == "registrations.rs").expect("registrations.rs");
    let at = functions(&fire.1).iter().find(|(n, _)| *n == "fire").expect("fire").1.start + 1;
    fire.1.insert_str(at, " let q = registrant_principal(o); ");
    let got = unlisted(&files);
    assert_eq!(got.len(), 2, "both uses are shown: {got:?}");
    assert!(got.iter().all(|p| p.contains("`fire` holds `registrant_principal` (2 found, 1 listed)")), "{got:?}");
}

#[test]
fn an_entry_whose_place_is_gone_fails() {
    let mut files = src();
    files.retain(|(f, _)| f != "bootstrap.rs" && f != "delegation.rs");
    let got = stale(&files);
    let has = |s: &str| got.iter().any(|p| p.contains(s));
    assert!(has("bootstrap.rs: the entry for `ensure_backing_object`"), "{got:?}");
    assert!(has("`delegation.rs::grant_state_and_actor`, which does not exist"), "{got:?}");
}

#[test]
fn a_place_that_stops_asking_fails() {
    let mut files = src();
    for (file, code) in &mut files {
        if file == "sse.rs" {
            *code = code.replace("refused_subjects::changes", "refused_subjects::unheard");
        }
    }
    let got = unasked(&files);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].starts_with("`sse.rs::sse_subscribe` is to ask"), "{got:?}");
}

#[test]
fn a_new_function_that_returns_a_principal_fails() {
    let file = |code: &str| [("a.rs".to_string(), code.to_string())];
    let new = file("fn owner_of(o: &str) -> Option<crate::auth::Principal> { None }");
    assert_eq!(
        unknown_constructors(&new),
        ["a.rs:1: `owner_of` returns a `Principal`: list it in `UNASKED` or `ASKED`"]
    );
    assert_eq!(unknown_constructors(&file("fn pair(&self) -> (&Rules, Principal) { x }")).len(), 1);
    for borrowed in ["&Principal", "&'a crate::Principal", "Option<&Arc<crate::Principal>>"] {
        assert!(
            unknown_constructors(&file(&format!("fn caller(&self) -> {borrowed} {{ p }}"))).is_empty(),
            "{borrowed}"
        );
    }
}
