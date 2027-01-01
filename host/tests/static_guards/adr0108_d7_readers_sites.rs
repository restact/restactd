//! ADR-0108 D7 — every verb-policy enforcement site routes
//! `Subject::Readers` through the resolver, and a NEW site cannot forget to.
//!
//! This is a source scan, because the failure it guards against is silent: a new
//! `policy.allows(..)` call that never learns about `readers:` compiles, passes
//! every existing test, and quietly treats the matcher as deny-all (or, worse,
//! as something else) at that one site.
//!
//! Contract with the implementer:
//! 1. Every call to `<policy>.allows(` outside `policy.rs` (non-test code) is a
//!    SITE. The inventory below is exact: a new site, a removed site, or a site
//!    moved to another file fails `site_inventory_is_exactly_the_pinned_set`, and
//!    the fix is to route the new site through the readers resolver and then
//!    update the pin, in that order.
//! 2. Every site must carry the marker `readers_resolver` / `ReadersResolver`
//!    (an identifier it uses, or a comment naming it) within the 25 lines
//!    ending at the call. Wiring a site means it actually has the resolver in
//!    scope, so the identifier appears naturally; a bare copy-paste of an old
//!    `allows(` line does not.
//! 3. `policy.rs` must not keep a constant-false `Subject::Readers(_)` arm.
//! 4. List matching stays behind `Policy::allows`: no `matches_ctx(` and no
//!    non-`Owner` `Subject::X.matches(` outside `policy.rs`, so there is one
//!    evaluation path to wire, not several.
//!
//! The verified inventory (16 sites), by `git grep -n 'allows(' -- host/src`:
//!   invoke.rs            x1  HTTP-verb route selection (webhook step 3): the real caller's `execute` check before the verb runs as anonymous
//!   management.rs        x5  verb-replacement `write` gate, and the check that skips preparing a write it will refuse; `deny()` (every management read/write gate) x1; `verb_access` (the caller's own `read` and `execute`) x2
//!   process_exec.rs      x2  observability pre-check (real enforcement runs in the worker's wasm_exec.rs); the HTTP-verb header-selection gate (`HttpRun::new`)
//!   registrations.rs     x1  `execute_refusal` (registrant's attenuated authority, create time)
//!   wasm_exec.rs         x2  `invoke_core` execute gate (direct + every compose hop + firings); observability pre-check
//!   wasm_exec/data.rs    x4  object-DELETE cascade `manage` precheck; the `manage` check of a DELETE at a path with no object; `accessor_read_advisory` read-or-manage gate on the verb's policy (x2)
//!   wasm_exec/manage.rs  x1  `query_refusal`: the caller's `execute` check before an undeclared query name is answered `400`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MARKERS: [&str; 2] = ["readers_resolver", "ReadersResolver"];
const WINDOW: usize = 25;

/// The exact, pinned inventory: (path under host/src, number of `.allows(` sites).
const PINNED: [(&str, usize); 7] = [
    ("invoke.rs", 1),
    ("management.rs", 5),
    ("process_exec.rs", 2),
    ("registrations.rs", 1),
    ("wasm_exec.rs", 2),
    ("wasm_exec/data.rs", 4),
    ("wasm_exec/manage.rs", 1),
];

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Production lines of a file: drop every `#[cfg(test)]` item (a `mod tests { .. }`
/// block, a `mod x;` declaration, or a single test-only fn/impl/struct), by brace
/// counting, and KEEP everything after it. (An earlier version truncated at the
/// first `#[cfg(test)]`, which hid the ~3,800 production lines after `lib.rs`'s
/// `mod http_tests;` and the code after `policy.rs`'s test-only resolver.)
pub(crate) fn production_lines(text: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut lines = text.lines();
    while let Some(l) = lines.next() {
        if l.trim() != "#[cfg(test)]" {
            v.push(l.to_string());
            continue;
        }
        // Skip further attributes, then the item itself.
        let mut depth: i64 = 0;
        let mut started = false;
        for item in lines.by_ref() {
            let t = item.trim_start();
            if !started && (t.starts_with("#[") || t.starts_with("///") || t.starts_with("//")) {
                continue;
            }
            for c in item.chars() {
                match c {
                    '{' => {
                        depth += 1;
                        started = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if started && depth <= 0 {
                break;
            }
            // A `;`-terminated item, or a struct/enum FIELD or struct-literal field
            // (`#[cfg(test)] read_calls: x,`), is one line and has no braces.
            if !started && (item.trim_end().ends_with(';') || item.trim_end().ends_with(',')) {
                break;
            }
            if depth < 0 {
                break;
            }
        }
    }
    v
}

fn is_comment(l: &str) -> bool {
    l.trim_start().starts_with("//")
}

fn is_site(l: &str) -> bool {
    // Exactly `.allows(`: the VERB-policy gate. The object-policy family
    // (`allows_read`, `allows_write_ctx`, ...) is a different type and must NEVER
    // evaluate `readers:` (D7 "Never evaluated outside verb policy").
    !is_comment(l) && l.contains(".allows(")
}

/// Sites in `lines` lacking a marker in the WINDOW lines ending at the call.
fn unwired_sites(lines: &[String]) -> Vec<usize> {
    let mut bad = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !is_site(l) {
            continue;
        }
        let from = i.saturating_sub(WINDOW);
        let wired = lines[from..=i].iter().any(|w| MARKERS.iter().any(|m| w.contains(m)));
        if !wired {
            bad.push(i + 1);
        }
    }
    bad
}

fn scan() -> (BTreeMap<String, usize>, Vec<(String, usize)>) {
    let mut files = Vec::new();
    rs_files(&src_dir(), &mut files);
    let mut counts = BTreeMap::new();
    let mut unwired = Vec::new();
    for f in files {
        let rel = f.strip_prefix(src_dir()).unwrap().to_string_lossy().replace('\\', "/");
        let name = rel.rsplit('/').next().unwrap();
        if rel == "policy.rs" || name.ends_with("_tests.rs") || name == "http_tests.rs" {
            continue;
        }
        let lines = production_lines(&std::fs::read_to_string(&f).unwrap());
        let n = lines.iter().filter(|l| is_site(l)).count();
        if n > 0 {
            counts.insert(rel.clone(), n);
        }
        for ln in unwired_sites(&lines) {
            unwired.push((rel.clone(), ln));
        }
    }
    (counts, unwired)
}

fn site_inventory_is_exactly_the_pinned_set() {
    let (counts, _) = scan();
    let want: BTreeMap<String, usize> = PINNED.iter().map(|(f, n)| (f.to_string(), *n)).collect();
    assert_eq!(
        counts, want,
        "the set of verb-policy `allows(` call sites changed. Route the new/moved site through \
         the readers resolver (ADR-0108 D7), THEN update PINNED in this file"
    );
}

fn every_site_routes_readers_through_the_resolver() {
    let (_, unwired) = scan();
    assert!(
        unwired.is_empty(),
        "these `allows(` sites do not reference the readers resolver (marker `readers_resolver` \
         within {WINDOW} lines above the call), so `readers:<path>` is not evaluated there: {unwired:?}"
    );
}

fn the_constant_deny_all_readers_arm_is_gone_from_policy_rs() {
    let text = std::fs::read_to_string(src_dir().join("policy.rs")).unwrap();
    let lines = production_lines(&text);
    let stub: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !is_comment(l) && l.contains("Subject::Readers(_) => false"))
        .map(|(i, _)| i + 1)
        .collect();
    assert!(
        stub.is_empty(),
        "policy.rs still has a constant-false `Subject::Readers(_)` arm at line(s) {stub:?}: the matcher must be live: \
         a constant arm leaves every site deny-all"
    );
}

fn list_matching_stays_behind_policy_allows() {
    let mut files = Vec::new();
    rs_files(&src_dir(), &mut files);
    let mut offenders = Vec::new();
    for f in files {
        let rel = f.strip_prefix(src_dir()).unwrap().to_string_lossy().replace('\\', "/");
        let name = rel.rsplit('/').next().unwrap();
        if rel == "policy.rs" || name.ends_with("_tests.rs") || name == "http_tests.rs" {
            continue;
        }
        for (i, l) in production_lines(&std::fs::read_to_string(&f).unwrap()).iter().enumerate() {
            if is_comment(l) {
                continue;
            }
            // `Subject::Owner` carries no matcher list and no resolver need (Manage
            // is implicit owner-only); every other direct match bypasses `Policy::allows`.
            let owner_only = l.contains("Subject::Owner.matches(") || l.contains("Subject::Owner.matches_ctx(");
            let direct = l.contains("matches_ctx(") || (l.contains("Subject::") && l.contains(".matches("));
            if direct && !owner_only {
                offenders.push(format!("{rel}:{}", i + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "subject-list matching outside policy.rs bypasses the single readers-aware path: {offenders:?}"
    );
}

// ---- the scanner itself must be able to fail (anti-vacuity) -----------------

fn lines_of(s: &str) -> Vec<String> {
    s.lines().map(String::from).collect()
}

fn scanner_flags_an_unwired_site_and_accepts_a_wired_one() {
    let unwired = lines_of("fn gate() {\n    if !policy.allows(Action::Execute, p) { deny() }\n}\n");
    assert_eq!(unwired_sites(&unwired), vec![2], "a bare allows( must be flagged");

    let wired = lines_of(
        "fn gate(ctx: &Ctx) {\n    let readers_resolver = ctx.readers_resolver();\n    \
         if !policy.allows(Action::Execute, p, &readers_resolver) { deny() }\n}\n",
    );
    assert!(unwired_sites(&wired).is_empty(), "a wired call must pass");

    let far = {
        let mut s = String::from("// readers_resolver\n");
        for _ in 0..40 {
            s.push_str("let x = 1;\n");
        }
        s.push_str("if policy.allows(a, p) {}\n");
        lines_of(&s)
    };
    assert_eq!(unwired_sites(&far).len(), 1, "a marker far above does not wire a distant site");

    assert!(!is_site("    // policy.allows(Action::Read, p) is documented here"));
    assert!(!is_site("let n = x.allows_write(principal);"), "object-policy family is not a verb site");
}

fn production_lines_skips_only_test_items_and_keeps_what_follows() {
    let src = "fn a() {}\n#[cfg(test)]\nmod http_tests;\nfn b() { policy.allows(x) }\n\
               #[cfg(test)]\nmod tests {\n    fn t() {}\n}\nfn c() {}\n";
    let got = production_lines(src);
    assert_eq!(got, vec!["fn a() {}", "fn b() { policy.allows(x) }", "fn c() {}"]);

    // N-2: a cfg(test) FIELD (and struct-literal field) is one line; what follows it,
    // up to and including the next `{`, is production code and must stay scanned.
    let field = "struct S {\n    a: u8,\n    #[cfg(test)]\n    t: u8,\n    b: u8,\n}\n\
                 fn after() { policy.allows(x) }\n\
                 let s = S {\n    #[cfg(test)]\n    t: 1,\n    a: 2,\n};\n";
    let got = production_lines(field);
    assert!(got.iter().any(|l| l.contains("fn after() { policy.allows(x) }")), "{got:?}");
    assert!(got.iter().any(|l| l.contains("a: 2,")), "{got:?}");
    assert!(!got.iter().any(|l| l.contains("t: u8") || l.contains("t: 1")), "{got:?}");
}

#[test]
fn adr0108_d7_readers_sites_batch_01() {
    batch!(
        site_inventory_is_exactly_the_pinned_set,
        every_site_routes_readers_through_the_resolver,
        the_constant_deny_all_readers_arm_is_gone_from_policy_rs,
        list_matching_stays_behind_policy_allows,
        scanner_flags_an_unwired_site_and_accepts_a_wired_one,
        production_lines_skips_only_test_items_and_keeps_what_follows,
    );
}
