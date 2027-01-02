#!/usr/bin/env bash
# Self-test of check-verb-types.py (restactd#483): a consistent fixture tree passes; each kind of
# drift fires. Fixtures are tiny stand-ins for wit/, sdk/ and the two runners.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-verb-types.py"
base="$(mktemp -d "${TMPDIR:-/tmp}/check-verb-types-test.XXXXXX")"; trap 'rm -rf "$base"' EXIT
t=""

mkfix() {
  t="$base/$1"; rm -rf "$t"
  mkdir -p "$t/wit" "$t/sdk/js" "$t/sdk/python" "$t/examples/js-runner/src/web" "$t/examples/py-runner/src"
  cat > "$t/wit/world.wit" <<'W'
package fx:plugin@0.1.0;
interface types { record e { code: string } }
interface host {
    // log: func(x: string);  (a comment, not a function)
    log: func(message: string);
}
interface object {
    variant property-value { text(string), json(string) }
    record query-object { path: string, properties: list<tuple<string, property-value>>, order-value: property-value }
    get: func(name: string) -> option<property-value>;
    get-at: func(path: string, name: string) -> option<property-value>;
    set: func(name: string, value: property-value);
    record shape { properties: list<string> }
    query: func(prefix: string) -> option<string>;
}
interface identity {
    subject: func() -> option<string>;
    is-anonymous: func() -> bool;
}
world w { import host; import object; import identity; }
W
  cat > "$t/sdk/bindings.json" <<'J'
{"version": 1,
 "functions": {
  "host.log": {"js": "log", "py": "log"},
  "object.get": {"js": "obj.get", "py": "obj.get", "value_return": true},
  "object.get-at": {"js": "obj.getAt", "py": "obj.get_at", "value_return": true},
  "object.set": {"js": "obj.set", "py": "obj.set", "value_params": ["value"]},
  "object.query": {"js": "obj.query", "py": null, "exempt": {"py": {"issue": 321}}},
  "identity.subject": {"js": "caller.subject", "py": "caller.subject"},
  "identity.is-anonymous": {"js": "caller.isAnonymous", "py": "caller.is_anonymous"}
 },
 "value_types": {"js": "RestactValue", "py": "PropertyValue"},
 "value_fields": [{"js": "RestactQueryRow.properties", "py": "QueryRow.properties"},
                  {"js": "RestactQueryRow.orderValue", "py": "QueryRow.order_value"}],
 "extras": {"js": ["console.log"], "py": []},
 "web": {"js": ["URL", "atob", "self"], "engine": ["atob"]}}
J
  cat > "$t/sdk/js/restact.d.ts" <<'D'
// Property values are typed JSON values; verb input is a string.
type RestactValue = string | number | boolean | null | RestactValue[] | { [key: string]: RestactValue };
interface RestactQueryRow {
  path: string;
  properties: { [name: string]: RestactValue };
  orderValue: RestactValue;
}
/** Log a line. */
declare function log(message: string): void;
declare const console: { log(message: string): void };
interface ObjectApi {
  get(name: string): RestactValue | null;
  getAt(path: string, name: string): RestactValue | null;
  set(name: string, value: RestactValue): void;
  query(req: { prefix: string; limit?: number }): { objects: unknown[] };
}
declare const obj: ObjectApi;
declare namespace caller {
  function subject(): string | null;
  function isAnonymous(): boolean;
}
declare function invoke(input: string): string;
declare function handle(input: string): object | undefined;
D
  cat > "$t/sdk/js/restact-web.d.ts" <<'D'
/** The WHATWG URL class. */
declare class URL {
  constructor(url: string, base?: string);
  href: string;
}
declare const self: typeof globalThis;
declare function atob(data: string): string;
D
  cat > "$t/sdk/python/restact.pyi" <<'P'
"""Property values are typed JSON values; verb input is a string."""
from typing import Any, Optional, Union
PropertyValue = Union[str, int, float, bool, list[Any], dict[str, Any]]
class QueryRow:
    properties: dict[str, PropertyValue]
    order_value: PropertyValue
def log(message: str) -> None: ...
class _Obj:
    def get(self, name: str) -> Optional[PropertyValue]: ...
    def get_at(self, path: str, name: str) -> Optional[PropertyValue]: ...
    def set(self, name: str, value: PropertyValue) -> None: ...
class _Caller:
    def subject(self) -> Optional[str]: ...
    def is_anonymous(self) -> bool: ...
obj: _Obj
caller: _Caller
P
  cat > "$t/sdk/python/__builtins__.pyi" <<'B'
from restact import log as log, obj as obj, caller as caller
B
  cat > "$t/examples/js-runner/src/lib.rs" <<'R'
static HOST_GLOBALS: [Lazy; 4] = [
    Lazy { name: c"log", init: log_global },
    Lazy { name: c"console", init: console_global },
    Lazy { name: c"obj", init: obj_global },
    Lazy { name: c"caller", init: caller_global },
];
fn install_globals(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    lazy::define(ctx, &HOST_GLOBALS, HOST_FLAGS)?;
    web::install(ctx)?;
    Ok(())
}
fn log_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    Ok(log_fn(ctx)?.into_value())
}
fn console_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let console = Object::new(ctx.clone())?;
    member(&console, "log", log_fn(ctx)?)?;
    Ok(console.into_value())
}
fn obj_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    member(&obj, "get", f)?;
    member(
        &obj,
        "getAt",
        f,
    )?;
    member(&obj, "query", f)?;
    member(&obj, "set", f)?;
    Ok(obj.into_value())
}
fn caller_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let caller = Object::new(ctx.clone())?;
    member(&caller, "subject", f)?;
    member(&caller, "isAnonymous", f)?;
    Ok(caller.into_value())
}
fn other() { member(&obj, "notThisOne", f); }
#[cfg(test)]
mod tests {
    const PINNED_GLOBALS: &[&str] = &[
        "URL",
        "atob",
        "caller",
        "console",
        "log",
        "obj",
        "self",
    ];
}
R
  cat > "$t/examples/js-runner/src/web/mod.rs" <<'R'
static GLOBALS: [Lazy; 1] = [
    Lazy { name: c"URL", init: url::url },
];
pub(crate) fn install(ctx: &Ctx<'_>) -> Result<()> {
    global.prop("self", Property::from(global.clone()).writable().configurable())?;
    Ok(())
}
R
  cat > "$t/examples/py-runner/src/lib.rs" <<'R'
const EXTERNALS: &[&str] = &["log"];
fn dispatch(function_name: &str, args: &CallArgs, receiver: Option<MontyUuid>) -> ExtFunctionResult {
    match function_name {
        "log" if bare => {}
        "get" if on(OBJ_INSTANCE) => X,
        "set" if on(OBJ_INSTANCE) => X,
        "get_at" if on(OBJ_INSTANCE) => {
        }
        "subject" if on(CALLER_INSTANCE) => X,
        "is_anonymous" if on(CALLER_INSTANCE) => X,
        _ => Y,
    }
}
fn names() { if lookup.name == "obj" {} else if lookup.name == "caller" {} }
R
}

ok() { python3 -I "$g" "$t" >/dev/null 2>&1 || { echo "selftest: $1 must pass" >&2; python3 -I "$g" "$t" >&2 || true; exit 1; }; }
bad() { # name, expected substring
  local out rc=0
  out="$(python3 -I "$g" "$t" 2>&1)" || rc=$?
  [ "$rc" -eq 1 ] || { echo "selftest: $1 must exit 1 (got $rc)" >&2; echo "$out" >&2; exit 1; }
  printf '%s' "$out" | grep -qF -- "$2" || { echo "selftest: $1 must report '$2'" >&2; echo "$out" >&2; exit 1; }
}
edit() { python3 -I - "$1" "$2" "$3" <<'E'
import sys
p, a, b = sys.argv[1:4]
s = open(p).read()
assert a in s, f"fixture edit target not found: {a!r} in {p}"
open(p, "w").write(s.replace(a, b, 1))
E
}

mkfix clean; ok "a consistent fixture"

# table against wit
mkfix wit-new; edit "$t/wit/world.wit" "subject: func" "subject: func() -> bool;
    extra: func"
bad "a wit function with no row" "identity.extra has no row"
mkfix row-unknown; edit "$t/sdk/bindings.json" '"host.log"' '"host.nope": {"js": "nope", "py": "nope"}, "host.log"'
bad "a row naming no wit function" "host.nope names no guest-imported"
mkfix not-imported; edit "$t/wit/world.wit" "import identity;" ""
bad "an interface the world does not import" "sdk/bindings.json row identity.subject"

# exemptions
mkfix ex-none; edit "$t/sdk/bindings.json" ', "exempt": {"py": {"issue": 321}}' ''
bad "a null side with no exemption" "object.query: py is null with no exemption"
mkfix ex-noissue; edit "$t/sdk/bindings.json" '{"issue": 321}' '{"note": "later"}'
bad "an exemption without an issue" "needs an integer issue"
mkfix ex-stale; edit "$t/sdk/bindings.json" '"py": null, "exempt": {"py": {"issue": 321}}' '"py": "obj.query", "exempt": {"py": {"issue": 321}}'
bad "a bound side that still has an exemption" "stale"
mkfix ex-bydesign; edit "$t/sdk/bindings.json" '{"issue": 321}' '{"by_design": "binary values stay out of scripts"}'
ok "a by_design exemption"

# JS types
mkfix js-missing; edit "$t/sdk/js/restact.d.ts" "  getAt(path: string, name: string): RestactValue | null;
" ""
bad "a member missing from the d.ts" "restact.d.ts does not declare obj.getAt"
mkfix js-extra; edit "$t/sdk/js/restact.d.ts" "  get(name: string): RestactValue | null;" "  get(name: string): RestactValue | null;
  invented(): void;"
bad "an extra member in the d.ts" "restact.d.ts declares obj.invented"
mkfix js-rename; edit "$t/sdk/js/restact.d.ts" "getAt(" "get_at("
bad "a renamed member in the d.ts (missing side)" "restact.d.ts does not declare obj.getAt"
bad "a renamed member in the d.ts (extra side)" "restact.d.ts declares obj.get_at"
mkfix js-ns-extra; edit "$t/sdk/js/restact.d.ts" "function isAnonymous(): boolean;" "function isAnonymous(): boolean;
  function actor(): string | null;"
bad "an extra namespace member in the d.ts" "restact.d.ts declares caller.actor"
mkfix js-global-extra; edit "$t/sdk/js/restact.d.ts" "declare function invoke" "declare function fetch(u: string): string;
declare function invoke"
bad "an extra global in the d.ts" "restact.d.ts declares fetch"
mkfix js-nohandle; edit "$t/sdk/js/restact.d.ts" "declare function handle(input: string): object | undefined;" ""
bad "a d.ts that does not document handle" "restact.d.ts does not document handle"
mkfix js-nofile; rm "$t/sdk/js/restact.d.ts"
bad "a missing d.ts" "sdk/js/restact.d.ts is missing"
mkfix js-params; edit "$t/sdk/js/restact.d.ts" "log(message: string): void };" "log(message: string, extra: number): void };"
ok "parameters are not members"

# Python types
mkfix py-missing; edit "$t/sdk/python/restact.pyi" "    def get_at(self, path: str, name: str) -> Optional[PropertyValue]: ..." ""
bad "a method missing from the pyi" "restact.pyi does not declare obj.get_at"
mkfix py-extra; edit "$t/sdk/python/restact.pyi" "obj: _Obj" "    def set_at_if(self) -> None: ...
obj: _Obj"
bad "a method the table exempts, declared anyway" "restact.pyi declares caller.set_at_if"
mkfix py-extra2; edit "$t/sdk/python/restact.pyi" "    def get(self" "    def invented(self) -> None: ...
    def get(self"
bad "an extra method in the pyi" "restact.pyi declares obj.invented"
mkfix py-rename; edit "$t/sdk/python/restact.pyi" "def is_anonymous" "def isAnonymous"
bad "a renamed method in the pyi (missing side)" "restact.pyi does not declare caller.is_anonymous"
bad "a renamed method in the pyi (extra side)" "restact.pyi declares caller.isAnonymous"
mkfix py-glob-extra; edit "$t/sdk/python/restact.pyi" "obj: _Obj" "def fetch(u: str) -> str: ...
obj: _Obj"
bad "an extra function in the pyi" "restact.pyi declares fetch"
mkfix py-syntax; edit "$t/sdk/python/restact.pyi" "def log(message: str) -> None: ..." "def log(message: str -> None: ..."
bad "a pyi that does not parse" "restact.pyi does not parse"
mkfix py-nofile; rm "$t/sdk/python/restact.pyi"
bad "a missing pyi" "sdk/python/restact.pyi is missing"

# __builtins__.pyi
mkfix bi-missing; edit "$t/sdk/python/__builtins__.pyi" ", caller as caller" ""
bad "a global missing from __builtins__.pyi" "__builtins__.pyi does not provide the global caller"
mkfix bi-extra; edit "$t/sdk/python/__builtins__.pyi" "obj as obj" "obj as obj, open as open"
bad "an extra global in __builtins__.pyi" "__builtins__.pyi provides open"
mkfix bi-undefined; edit "$t/sdk/python/__builtins__.pyi" "log as log" "log as log, compose as compose"
bad "a re-export restact.pyi does not define" "imports compose from restact"
mkfix bi-nofile; rm "$t/sdk/python/__builtins__.pyi"
bad "a missing __builtins__.pyi" "__builtins__.pyi is missing"

# runners
mkfix jsr-missing; edit "$t/examples/js-runner/src/lib.rs" 'member(&caller, "isAnonymous", f)?;' ''
bad "a name the JS runner does not install" "js-runner does not install caller.isAnonymous"
mkfix jsr-extra; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; member(&obj, "shapeAt", f)?;'
bad "a name the JS runner installs unlisted" "js-runner installs obj.shapeAt"
mkfix jsr-wrongfn; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' ''
edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "notThisOne", f);' 'member(&obj, "query", f);'
bad "a registration outside the builder does not count" "js-runner does not install obj.query"
mkfix pyr-ext; edit "$t/examples/py-runner/src/lib.rs" '&["log"]' '&["log", "compose"]'
bad "an EXTERNALS entry the table lacks" "py-runner EXTERNALS has compose"
mkfix pyr-ext-missing; edit "$t/examples/py-runner/src/lib.rs" '&["log"]' '&[]'
bad "an EXTERNALS entry missing" "py-runner EXTERNALS lacks log"
mkfix pyr-arm-missing; edit "$t/examples/py-runner/src/lib.rs" '"get_at" if on(OBJ_INSTANCE)' '"get_at_x" if on(OBJ_INSTANCE)'
bad "a method arm missing" "py-runner dispatch has no arm for obj.get_at"
mkfix pyr-arm-extra; edit "$t/examples/py-runner/src/lib.rs" '"subject" if on(CALLER_INSTANCE)' '"set_at_if" if on(OBJ_INSTANCE) => X,
        "subject" if on(CALLER_INSTANCE)'
bad "a method arm the table exempts" "py-runner dispatch has an arm for obj.set_at_if"
mkfix pyr-ns; edit "$t/examples/py-runner/src/lib.rs" 'lookup.name == "caller"' 'lookup.name == "callr"'
bad "an unbound namespace global" "py-runner does not bind the caller global"

# runner parsing: forms the checker must not miss
mkfix pyr-or; edit "$t/examples/py-runner/src/lib.rs" '"subject" if on(CALLER_INSTANCE)' '"set_at_if" | "query" if on(OBJ_INSTANCE) => X,
        "subject" if on(CALLER_INSTANCE)'
bad "an or-pattern dispatch arm" "py-runner dispatch has an arm for obj.query"
mkfix pyr-plain; edit "$t/examples/py-runner/src/lib.rs" '_ => Y,' '"fetch" => X,
        _ => Y,'
bad "an unguarded dispatch arm" "dispatch arm for fetch has no receiver guard"
mkfix pyr-split; edit "$t/examples/py-runner/src/lib.rs" '"subject" if on(CALLER_INSTANCE)' '"set_at_if"
        | "query" if on(OBJ_INSTANCE) => X,
        "subject" if on(CALLER_INSTANCE)'
bad "a dispatch pattern split across lines" "split across lines"
mkfix pyr-fnarm; edit "$t/examples/py-runner/src/lib.rs" '_ => Y,' '"fetch" if bare => X,
        _ => Y,'
bad "a function arm the table lacks" "py-runner dispatch has an arm for fetch"
mkfix pyr-newns; edit "$t/examples/py-runner/src/lib.rs" 'lookup.name == "caller" {}' 'lookup.name == "caller" {} else if lookup.name == "llm" {}'
bad "a new namespace global in the py-runner" "py-runner binds the llm global"
mkfix pyr-orok; edit "$t/examples/py-runner/src/lib.rs" '"subject" if on(CALLER_INSTANCE)' '"subject" | "subject" if on(CALLER_INSTANCE)'
ok "an or-pattern of listed names"
mkfix pyr-fn-unguarded; edit "$t/examples/py-runner/src/lib.rs" '"log" if bare' '"log"'
bad "a function arm with no guard, so obj.log() resolves" "dispatch arm for log has no receiver guard"
mkfix pyr-meth-unguarded; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE)' '"get"'
bad "a method arm with no guard" "dispatch arm for get has no receiver guard"
mkfix pyr-wrong-recv; edit "$t/examples/py-runner/src/lib.rs" '"subject" if on(CALLER_INSTANCE)' '"subject" if on(OBJ_INSTANCE)'
bad "a method on another object (missing side)" "py-runner dispatch has no arm for caller.subject"
bad "a method on another object (extra side)" "py-runner dispatch has an arm for obj.subject"
mkfix pyr-fn-as-method; edit "$t/examples/py-runner/src/lib.rs" '"log" if bare' '"log" if on(OBJ_INSTANCE)'
bad "a function that only answers as a method" "py-runner dispatch has no arm for log"
mkfix pyr-guard-unknown; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE)' '"get" if bare || on(OBJ_INSTANCE)'
bad "a guard the gate cannot read" "dispatch arm for get has a guard the gate cannot read"
mkfix pyr-no-match; edit "$t/examples/py-runner/src/lib.rs" 'match function_name {' 'match renamed {'
rc=0; python3 -I "$g" "$t" >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ] || { echo "selftest: a dispatch without its match must exit 2 (got $rc)" >&2; exit 1; }

# an arm the indent rule would miss
mkfix pyr-second-match; edit "$t/examples/py-runner/src/lib.rs" '    match function_name {' '    let early = match function_name {
        "fetch" if bare => X,
        _ => Y,
    };
    match function_name {'
bad "a second match on the function name" "dispatch matches function_name 2 times"
mkfix pyr-rebind; edit "$t/examples/py-runner/src/lib.rs" '_ => Y,' 'other if bare => match other {
            "fetch" => X,
            _ => Y,
        },'
bad "a catch-all arm that matches the name again" "dispatch matches other, the function name, inside an arm"
mkfix pyr-indent; edit "$t/examples/py-runner/src/lib.rs" '        _ => Y,' '            "fetch" if bare => X,
        _ => Y,'
bad "an arm away from the arm indent" "dispatch arm is not at the arm indent"
mkfix pyr-dotted; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE)' '"obj.get" if bare'
bad "a dotted literal posing as a method" "dispatch arm obj.get is not a plain name"
mkfix pyr-let; edit "$t/examples/py-runner/src/lib.rs" '    match function_name {' '    let result = match function_name {'
ok "a match bound by a let"

# lines inside an arm's body are not arms
mkfix pyr-body-str; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE) => X,' '"get" if on(OBJ_INSTANCE) => with_strs(
            "a string on its own line",
            args,
        ),'
ok "a multi-line call with a string on its own line"
mkfix pyr-body-match; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE) => X,' '"get" if on(OBJ_INSTANCE) => match kind {
            "left" | "right" => X,
            _ => Y,
        },'
ok "a nested match with string arms"
mkfix pyr-body-closure; edit "$t/examples/py-runner/src/lib.rs" '"get" if on(OBJ_INSTANCE) => X,' '"get" if on(OBJ_INSTANCE) => with_strs(
            args,
            |[n]| X,
        ),'
ok "a closure on its own line"

mkfix jsr-prop; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; obj.prop("extra", f)?;'
bad "a member defined with .prop(" "obj_global uses \`obj.prop\`"
mkfix jsr-set; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; obj.set("extra", f)?;'
bad "a member assigned with .set(" "obj_global uses \`obj.set\`"
mkfix jsr-helper; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; add_members(&ctx, &obj)?;'
bad "a member installed from a helper" "obj_global uses \`obj)\`"
mkfix jsr-const; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; member(&obj, NAME, f)?;'
bad "a const-named member" "obj_global uses \`obj,\`"
mkfix jsr-nopublish; edit "$t/examples/js-runner/src/lib.rs" 'Lazy { name: c"obj", init: obj_global },' ''
bad "the obj global never published" "never publishes the obj global"
mkfix jsr-wrongpub; edit "$t/examples/js-runner/src/lib.rs" 'init: obj_global' 'init: caller_global'
bad "obj published from the wrong object" "publishes obj from caller"
mkfix jsr-nobuilder; edit "$t/examples/js-runner/src/lib.rs" 'init: obj_global' 'init: missing_global'
bad "a builder the file does not have" "builds obj with missing_global"
mkfix jsr-entryform; edit "$t/examples/js-runner/src/lib.rs" 'Lazy { name: c"obj", init: obj_global },' 'Lazy { name: c"obj", init: obj_global }, lazy_entry(c"extra"),'
bad "a registry entry built by a helper" "HOST_GLOBALS has an entry in a form the gate cannot read"
mkfix jsr-undefined; edit "$t/examples/js-runner/src/lib.rs" 'lazy::define(ctx, &HOST_GLOBALS, HOST_FLAGS)?;' ''
bad "a registry nothing defines" "install_globals does not define HOST_GLOBALS"
mkfix jsr-second; edit "$t/examples/js-runner/src/lib.rs" 'web::install(ctx)?;' 'web::install(ctx)?; lazy::define(ctx, &EXTRA_GLOBALS, HOST_FLAGS)?;'
bad "a second registry" "install_globals defines another registry beside HOST_GLOBALS"
mkfix jsr-early; edit "$t/examples/js-runner/src/lib.rs" 'member(&obj, "query", f)?;' 'member(&obj, "query", f)?; if wide() { let all = o()?; member(&all, "hidden", f)?; return Ok(all.into_value()); }'
bad "an early return of another object" "obj_global gives members to \`all\`"
mkfix jsr-direct; edit "$t/examples/js-runner/src/lib.rs" 'web::install(ctx)?;' 'web::install(ctx)?; ctx.globals().set("extra", f)?;'
bad "a global installed beside the registry" "a host global goes into HOST_GLOBALS"

# d.ts forms
mkfix js-fnvar; edit "$t/sdk/js/restact.d.ts" "declare function log(message: string): void;" "declare var log: (message: string) => void;"
ok "a function-typed var global"
mkfix js-fnvar-extra; edit "$t/sdk/js/restact.d.ts" "declare function invoke" "declare var fetch: (u: string) => string;
declare function invoke"
bad "an extra function-typed var global" "restact.d.ts declares fetch"
mkfix js-class; edit "$t/sdk/js/restact.d.ts" "declare function invoke" "declare class Foo { run(): void }
declare function invoke"
bad "a declared class" "restact.d.ts declares Foo"
mkfix js-extends; edit "$t/sdk/js/restact.d.ts" "interface ObjectApi {" "interface Base { sneaky(): void }
interface ObjectApi extends Base {"
bad "a member inherited through extends" "restact.d.ts declares obj.sneaky"
mkfix js-extends-ok; edit "$t/sdk/js/restact.d.ts" "  get(name: string): RestactValue | null;
" ""
edit "$t/sdk/js/restact.d.ts" "interface ObjectApi {" "interface Base { get(name: string): RestactValue | null }
interface ObjectApi extends Base {"
ok "a listed member inherited through extends"
mkfix js-global; edit "$t/sdk/js/restact.d.ts" "declare function invoke" "declare global { var sneaky: number }
declare function invoke"
bad "declare global" "not read by the gate"

# pyi forms
mkfix py-base; edit "$t/sdk/python/restact.pyi" "class _Obj:" "class _Base:
    def sneaky(self) -> None: ...
class _Obj(_Base):"
bad "a method inherited from a base class" "restact.pyi declares obj.sneaky"
mkfix py-base-ok; edit "$t/sdk/python/restact.pyi" "    def get_at(self, path: str, name: str) -> Optional[PropertyValue]: ..." ""
edit "$t/sdk/python/restact.pyi" "class _Obj:" "class _Base:
    def get_at(self, path: str, name: str) -> Optional[PropertyValue]: ...
class _Obj(_Base):"
ok "a listed method inherited from a base class"
mkfix py-if; edit "$t/sdk/python/restact.pyi" "obj: _Obj" "import sys
if sys.version_info >= (3, 9):
    def fetch(u: str) -> str: ...
obj: _Obj"
bad "a declaration under a top-level if" "restact.pyi declares fetch"
mkfix py-if-ok; edit "$t/sdk/python/restact.pyi" "def log(message: str) -> None: ..." "import sys
if sys.version_info >= (3, 9):
    def log(message: str) -> None: ...
else:
    def log(message: str) -> None: ..."
ok "a listed declaration under a top-level if"
mkfix bi-syntax; edit "$t/sdk/python/__builtins__.pyi" "log as log," "log as log ->"
bad "a __builtins__.pyi that does not parse" "__builtins__.pyi does not parse"
mkfix bi-if; edit "$t/sdk/python/__builtins__.pyi" "from restact import log as log, obj as obj, caller as caller" "from restact import log as log, obj as obj, caller as caller
import sys
if sys.platform == 'x':
    open = 1"
bad "a global under an if in __builtins__.pyi" "__builtins__.pyi provides open"

# exemption values
mkfix ex-empty; edit "$t/sdk/bindings.json" '{"issue": 321}' '{"by_design": "  "}'
bad "an empty by_design" "needs an integer issue or a by_design reason"
mkfix ex-bool; edit "$t/sdk/bindings.json" '{"issue": 321}' '{"issue": true}'
bad "a boolean issue" "needs an integer issue or a by_design reason"

# property value types: every position the table marks must use the tier's alias, never a string
subst() { python3 -I - "$1" "$2" "$3" <<'E'
import sys
p, a, b = sys.argv[1:4]
s = open(p).read()
assert a in s, f"fixture substitution target not found: {a!r} in {p}"
open(p, "w").write(s.replace(a, b))
E
}
mkfix val-js-param; edit "$t/sdk/js/restact.d.ts" "set(name: string, value: RestactValue)" "set(name: string, value: string)"
bad "a string-typed value parameter in the d.ts" "restact.d.ts: obj.set parameter \`value\` is typed \`string\`"
mkfix val-js-return; edit "$t/sdk/js/restact.d.ts" "get(name: string): RestactValue | null;" "get(name: string): string | null;"
bad "a string-typed value return in the d.ts" "restact.d.ts: obj.get return is typed \`string | null\`"
mkfix val-js-mixed; edit "$t/sdk/js/restact.d.ts" "set(name: string, value: RestactValue)" "set(name: string, value: string | RestactValue)"
bad "a value parameter that still allows a string" "which still allows a plain string"
mkfix val-js-map; edit "$t/sdk/js/restact.d.ts" "properties: { [name: string]: RestactValue }" "properties: { [name: string]: string }"
bad "a string-valued row properties map in the d.ts" "restact.d.ts: RestactQueryRow.properties is typed"
mkfix val-js-order; edit "$t/sdk/js/restact.d.ts" "orderValue: RestactValue" "orderValue: string"
bad "a string-typed row order value in the d.ts" "restact.d.ts: RestactQueryRow.orderValue is typed"
mkfix val-js-noalias; edit "$t/sdk/js/restact.d.ts" "type RestactValue = string | number | boolean | null | RestactValue[] | { [key: string]: RestactValue };" ""
bad "a d.ts that never declares the value alias" "restact.d.ts does not declare the RestactValue type"
mkfix val-js-aliasstr; edit "$t/sdk/js/restact.d.ts" "type RestactValue = string | number | boolean | null | RestactValue[] | { [key: string]: RestactValue };" "type RestactValue = string;"
bad "a value alias that is only a string" "declares RestactValue without a number member"
mkfix val-js-rename; subst "$t/sdk/js/restact.d.ts" RestactValue Json; subst "$t/sdk/bindings.json" '"RestactValue"' '"Json"'
ok "a value alias under another name"
mkfix val-js-stale; edit "$t/sdk/js/restact.d.ts" "// Property values are typed JSON values; verb input is a string." "// Property values and verb input are strings."
bad "a d.ts header that still says property values are strings" "restact.d.ts still says property values are strings"
mkfix val-js-header-ok; edit "$t/sdk/js/restact.d.ts" "// Property values are typed JSON values; verb input is a string." "// Property values are strings or JSON values."
ok "a header that names both kinds of value"
mkfix val-js-noparam; edit "$t/sdk/bindings.json" '"value_params": ["value"]' '"value_params": ["payload"]'
bad "a table row naming a parameter the d.ts lacks" "restact.d.ts: obj.set has no parameter \`payload\`"
mkfix val-js-nofield; edit "$t/sdk/bindings.json" '"RestactQueryRow.orderValue"' '"RestactQueryRow.gone"'
bad "a table field the d.ts lacks" "restact.d.ts: cannot find the field RestactQueryRow.gone"

mkfix val-py-param; edit "$t/sdk/python/restact.pyi" "def set(self, name: str, value: PropertyValue)" "def set(self, name: str, value: str)"
bad "a str-typed value parameter in the pyi" "restact.pyi: obj.set parameter \`value\` is typed \`str\`"
mkfix val-py-return; edit "$t/sdk/python/restact.pyi" "def get(self, name: str) -> Optional[PropertyValue]" "def get(self, name: str) -> Optional[str]"
bad "a str-typed value return in the pyi" "restact.pyi: obj.get return is typed \`Optional[str]\`"
mkfix val-py-mixed; edit "$t/sdk/python/restact.pyi" "def set(self, name: str, value: PropertyValue)" "def set(self, name: str, value: Union[str, PropertyValue])"
bad "a pyi value parameter that still allows a str" "which still allows a plain string"
mkfix val-py-map; edit "$t/sdk/python/restact.pyi" "properties: dict[str, PropertyValue]" "properties: dict[str, str]"
bad "a str-valued row properties dict in the pyi" "restact.pyi: QueryRow.properties is typed"
mkfix val-py-order; edit "$t/sdk/python/restact.pyi" "order_value: PropertyValue" "order_value: str"
bad "a str-typed row order value in the pyi" "restact.pyi: QueryRow.order_value is typed"
mkfix val-py-noalias; edit "$t/sdk/python/restact.pyi" "PropertyValue = Union[str, int, float, bool, list[Any], dict[str, Any]]" ""
bad "a pyi that never declares the value alias" "restact.pyi does not declare the PropertyValue type"
mkfix val-py-aliasstr; edit "$t/sdk/python/restact.pyi" "PropertyValue = Union[str, int, float, bool, list[Any], dict[str, Any]]" "PropertyValue = str"
bad "a value alias that is only a str" "declares PropertyValue without an int member"
mkfix val-py-rename; subst "$t/sdk/python/restact.pyi" PropertyValue Json; subst "$t/sdk/bindings.json" '"PropertyValue"' '"Json"'
ok "a value alias under another name"
mkfix val-py-stale; edit "$t/sdk/python/restact.pyi" "Property values are typed JSON values; verb input is a string." "Property values and verb input are strings."
bad "a pyi docstring that still says property values are strings" "restact.pyi still says property values are strings"
mkfix val-py-noparam; edit "$t/sdk/bindings.json" '"value_params": ["value"]' '"value_params": ["payload"]'
bad "a table row naming a parameter the pyi lacks" "restact.pyi: obj.set has no parameter \`payload\`"

# the value positions are read from the wit, so no table entry can be deleted to silence the type check
mkfix wit-nofields; subst "$t/sdk/bindings.json" '"value_fields": [{"js": "RestactQueryRow.properties", "py": "QueryRow.properties"},
                  {"js": "RestactQueryRow.orderValue", "py": "QueryRow.order_value"}],' '"value_fields": [],'
bad "a table with no value_fields" "value_fields (js) lists [], but wit carries ['orderValue', 'properties'] as property-value"
mkfix wit-nofields-key; subst "$t/sdk/bindings.json" '"value_fields": [{"js": "RestactQueryRow.properties", "py": "QueryRow.properties"},
                  {"js": "RestactQueryRow.orderValue", "py": "QueryRow.order_value"}],' ''
bad "a table without the value_fields key" "value_fields (py) lists [], but wit carries ['order_value', 'properties'] as property-value"
mkfix wit-onefield; subst "$t/sdk/bindings.json" ',
                  {"js": "RestactQueryRow.orderValue", "py": "QueryRow.order_value"}' ''
bad "a table that lists one of the two value fields" "value_fields (js) lists ['properties']"
mkfix wit-noparams; edit "$t/sdk/bindings.json" ', "value_params": ["value"]' ''
bad "an object.set row without its value_params" "row object.set: value_params is [], but wit carries ['value'] as property-value"
mkfix wit-noreturn; edit "$t/sdk/bindings.json" '"object.get": {"js": "obj.get", "py": "obj.get", "value_return": true}' '"object.get": {"js": "obj.get", "py": "obj.get"}'
bad "an object.get row without its value_return" "row object.get: value_return is False, but wit says True"
mkfix wit-extraparam; edit "$t/sdk/bindings.json" '"value_params": ["value"]' '"value_params": ["value", "name"]'
bad "a row marking a parameter the wit does not type as a value" "row object.set: value_params is ['value', 'name'], but wit carries ['value']"
mkfix wit-extrareturn; edit "$t/sdk/bindings.json" '"identity.subject": {"js": "caller.subject", "py": "caller.subject"}' '"identity.subject": {"js": "caller.subject", "py": "caller.subject", "value_return": true}'
bad "a row marking a return the wit does not type as a value" "row identity.subject: value_return is True, but wit says False"
mkfix wit-newvalue; edit "$t/wit/world.wit" "subject: func() -> option<string>;" "subject: func() -> option<property-value>;"
bad "a wit return that became a value, with no table entry" "row identity.subject: value_return is False, but wit says True"
mkfix wit-newfield; edit "$t/wit/world.wit" "record query-object { path: string," "record query-object { extra: property-value, path: string,"
bad "a wit record field that became a value, with no table entry" "value_fields (js) lists ['orderValue', 'properties'], but wit carries ['extra', 'orderValue', 'properties']"

# a type continued on the next line is read whole
mkfix val-js-wrap-lead; edit "$t/sdk/js/restact.d.ts" "get(name: string): RestactValue | null;" "get(name: string): RestactValue | null
    | string;"
bad "a value return whose string arm starts the next line" "restact.d.ts: obj.get return is typed"
mkfix val-js-wrap-trail; edit "$t/sdk/js/restact.d.ts" "get(name: string): RestactValue | null;" "get(name: string): RestactValue |
    string;"
bad "a value return whose string arm ends the next line" "which still allows a plain string"
mkfix val-js-wrap-ok; edit "$t/sdk/js/restact.d.ts" "get(name: string): RestactValue | null;" "get(name: string): RestactValue
    | null;"
ok "a value return wrapped before its null arm"

# a return may be a record of the same file: its values have the alias, its lists of names are strings
js_rec() { # case, the fields of the record
  mkfix "$1"; edit "$t/sdk/js/restact.d.ts" "interface ObjectApi {" "interface Many { $2 }
interface ObjectApi {"
  edit "$t/sdk/js/restact.d.ts" "  get(name: string): RestactValue | null;" "  get(name: string): RestactValue | null;
  get(name: string, options: { maxBytes: number }): Many;"
}
js_rec val-js-rec "properties: { [name: string]: RestactValue | undefined }; tooLarge: string[];"
ok "a record of values and a list of names in the d.ts"
js_rec val-js-rec-map "properties: { [name: string]: string }; tooLarge: string[];"
bad "a record with a string-valued map in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, whose field \`properties\` is typed"
js_rec val-js-rec-plain "properties: { [name: string]: RestactValue }; first: string;"
bad "a record with a plain string field in the d.ts" "whose field \`first\` is typed \`string\`"
js_rec val-js-rec-none "tooLarge: string[];"
bad "a record without a value in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-method "properties: { [name: string]: RestactValue }; first(): string;"
bad "a record with a method in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-quoted 'properties: { [name: string]: RestactValue }; "first": string;'
bad "a record with a quoted field in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-index "properties: { [name: string]: RestactValue }; [name: string]: string;"
bad "a record with an index signature in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-getter "properties: { [name: string]: RestactValue }; get first(): string;"
bad "a record with a getter in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-list "properties: { [name: string]: RestactValue }; values: string[];"
bad "a record with another list of strings in the d.ts" "whose field \`values\` is typed \`string[]\`"
js_rec val-js-rec-field-twice "first: string; first: RestactValue;"
bad "a record with a field declared twice in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
js_rec val-js-rec-twice "properties: { [name: string]: RestactValue }; } interface Many { first: string;"
bad "a record declared twice in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
mkfix val-js-rec-and; edit "$t/sdk/js/restact.d.ts" "interface ObjectApi {" "type Many = { properties: RestactValue } & { first: string };
interface ObjectApi {"
edit "$t/sdk/js/restact.d.ts" "get(name: string): RestactValue | null;" "get(name: string): Many;"
bad "a record that is an intersection in the d.ts" "restact.d.ts: obj.get return is typed \`Many\`, not the RestactValue type"
py_rec() { # case, the body of the class
  mkfix "$1"; edit "$t/sdk/python/restact.pyi" "class _Obj:" "class Many:
$2
class _Obj:"
  edit "$t/sdk/python/restact.pyi" "    def set(self" "    def get(self, name: str, *, max_bytes: int) -> Many: ...
    def set(self"
}
py_rec val-py-rec '    """Values."""
    properties: dict[str, PropertyValue]
    too_large: list[str]'
ok "a record of values and a list of names in the pyi"
py_rec val-py-rec-map "    properties: dict[str, str]
    too_large: list[str]"
bad "a record with a str-valued dict in the pyi" "restact.pyi: obj.get return is typed \`Many\`, whose field \`properties\` is typed"
py_rec val-py-rec-plain "    properties: dict[str, PropertyValue]
    first: str"
bad "a record with a plain str field in the pyi" "whose field \`first\` is typed \`str\`"
py_rec val-py-rec-list "    properties: dict[str, PropertyValue]
    values: list[str]"
bad "a record with another list of str in the pyi" "whose field \`values\` is typed \`list[str]\`"
py_rec val-py-rec-field-twice "    first: str
    first: PropertyValue"
bad "a record with a field declared twice in the pyi" "restact.pyi: obj.get return is typed \`Many\`, not the PropertyValue type"
py_rec val-py-rec-twice "    properties: dict[str, PropertyValue]
class Many:
    first: str"
bad "a record declared twice in the pyi" "restact.pyi: obj.get return is typed \`Many\`, not the PropertyValue type"
py_rec val-py-rec-none "    too_large: list[str]"
bad "a record without a value in the pyi" "restact.pyi: obj.get return is typed \`Many\`, not the PropertyValue type"
py_rec val-py-rec-method "    properties: dict[str, PropertyValue]
    def first(self) -> str: ..."
bad "a record with a method in the pyi" "restact.pyi: obj.get return is typed \`Many\`, not the PropertyValue type"

# cannot run (exit 2)
cant() { local rc=0; python3 -I "$g" "$t" >/dev/null 2>&1 || rc=$?; [ "$rc" -eq 2 ] || { echo "selftest: $1 must exit 2 (got $rc)" >&2; exit 1; }; }
mkfix no-install; edit "$t/examples/js-runner/src/lib.rs" "fn install_globals" "fn install_other"
cant "a JS runner without install_globals"
mkfix no-registry; edit "$t/examples/js-runner/src/lib.rs" "static HOST_GLOBALS" "static OTHER_GLOBALS"
cant "a JS runner without HOST_GLOBALS"
mkfix no-externals; edit "$t/examples/py-runner/src/lib.rs" "EXTERNALS" "OTHERS"
cant "a py runner without EXTERNALS"
mkfix no-dispatch; edit "$t/examples/py-runner/src/lib.rs" "fn dispatch" "fn other"
cant "a py runner without dispatch"
mkfix ver2; edit "$t/sdk/bindings.json" '"version": 1' '"version": 2'
cant "a bindings.json version other than 1"
mkfix ver-float; edit "$t/sdk/bindings.json" '"version": 1' '"version": 1.0'
cant "a bindings.json version that is a float"
mkfix no-valuetypes; edit "$t/sdk/bindings.json" '"value_types": {"js": "RestactValue", "py": "PropertyValue"},' ''
cant "a bindings.json without value_types"
mkfix ver-missing; edit "$t/sdk/bindings.json" '"version": 1,' ''
cant "a bindings.json without a version"

# cannot run
mkfix no-table; rm "$t/sdk/bindings.json"
rc=0; python3 -I "$g" "$t" >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ] || { echo "selftest: a missing bindings.json must exit 2 (got $rc)" >&2; exit 1; }

# web globals (restactd#2198): the d.ts, the pinned list, the lazy registry and the engine list agree
mkfix web-ok; ok "a consistent web list"
mkfix web-nodecl; edit "$t/sdk/js/restact-web.d.ts" "declare class URL {
  constructor(url: string, base?: string);
  href: string;
}" ""
bad "a web global with no declaration" "restact-web.d.ts does not declare URL"
mkfix web-extra; edit "$t/sdk/js/restact-web.d.ts" "declare function atob" "declare function fetch(u: string): string;
declare function atob"
bad "a declaration the web list lacks" "restact-web.d.ts declares fetch, which sdk/bindings.json does not list under web"
mkfix web-nested; edit "$t/sdk/js/restact-web.d.ts" "  href: string;" "  href: string;
  toJSON(): string;"
ok "members of a web class are not names"
mkfix web-unpinned; edit "$t/examples/js-runner/src/lib.rs" '        "URL",
' ''
bad "a web global the runner's pinned list lacks" "web global URL is not in PINNED_GLOBALS"
mkfix web-unpinned-engine; edit "$t/examples/js-runner/src/lib.rs" '        "atob",
' ''
bad "an engine web global the pinned list lacks" "web global atob is not in PINNED_GLOBALS"
mkfix web-lazy-unlisted; edit "$t/examples/js-runner/src/web/mod.rs" 'Lazy { name: c"URL", init: url::url },' 'Lazy { name: c"URL", init: url::url },
    Lazy { name: c"TextEncoder", init: text::encoder },'
bad "a lazy global the web list lacks" "web/mod.rs registers TextEncoder, which sdk/bindings.json does not list under web"
mkfix web-lazy-gone; edit "$t/examples/js-runner/src/web/mod.rs" 'Lazy { name: c"URL", init: url::url },' ''
bad "a web global nothing registers" "web list names URL, which web/mod.rs does not register and the engine list does not name"
mkfix web-engine-lazy; edit "$t/sdk/bindings.json" '"engine": ["atob"]' '"engine": ["atob", "URL"]'
bad "an engine name that web/mod.rs registers too" "web engine list names URL, which web/mod.rs registers"
mkfix web-engine-unlisted; edit "$t/sdk/bindings.json" '"engine": ["atob"]' '"engine": ["atob", "performance"]'
bad "an engine name the web list lacks" "web engine list names performance, which the web list does not"
mkfix web-noself; edit "$t/examples/js-runner/src/web/mod.rs" 'global.prop("self"' 'global.prop("selves"'
bad "a self the install does not define" "web/mod.rs does not install self"
mkfix web-self-unlisted; edit "$t/sdk/bindings.json" '"URL", "atob", "self"' '"URL", "atob"'
bad "a self the web list lacks" "web/mod.rs installs self, which sdk/bindings.json does not list under web"
mkfix web-nofile; rm "$t/sdk/js/restact-web.d.ts"
bad "a missing web d.ts" "sdk/js/restact-web.d.ts is missing"
mkfix web-nomod; rm "$t/examples/js-runner/src/web/mod.rs"
bad "a missing web/mod.rs" "examples/js-runner/src/web/mod.rs is missing"
mkfix web-global-form; edit "$t/sdk/js/restact-web.d.ts" "declare function atob" "declare global { var sneaky: number }
declare function atob"
bad "declare global in the web d.ts" "restact-web.d.ts: `declare global`"
mkfix web-overlap; edit "$t/sdk/js/restact.d.ts" "declare function invoke" "declare function atob(data: string): string;
declare function invoke"
bad "a web name declared in restact.d.ts too" "restact.d.ts declares atob"
mkfix web-overlap-web; edit "$t/sdk/js/restact-web.d.ts" "declare function atob" "declare function log(m: string): void;
declare function atob"
bad "a restact.d.ts name declared in the web d.ts" "restact-web.d.ts declares log, which sdk/bindings.json does not list under web"
mkfix web-nokey; python3 -I - "$t/sdk/bindings.json" <<'E'
import json, sys
p = sys.argv[1]
d = json.load(open(p)); del d["web"]
open(p, "w").write(json.dumps(d))
E
cant "a bindings.json without the web key"
mkfix web-nopin; edit "$t/examples/js-runner/src/lib.rs" "PINNED_GLOBALS" "RENAMED_GLOBALS"
cant "a JS runner without PINNED_GLOBALS"

echo "check-verb-types-test: ok"
