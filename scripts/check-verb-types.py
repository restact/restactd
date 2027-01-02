#!/usr/bin/env python3
"""Parity gate for the script-tier editor types (restactd#483).

sdk/bindings.json is the script-visible surface of the guest-imported WIT interfaces, as the JS and
Python runners expose it. This gate checks, in both directions:

  1. every function in a guest-imported wit/*.wit interface has a row, and every row names one;
  2. every non-null name is declared in the type file for its tier AND installed by the runner
     (examples/js-runner/src/lib.rs, examples/py-runner/src/lib.rs);
  3. the type files and the runners declare nothing the table does not list (no invented API);
  4. every null side carries an exemption: {"issue": <int>} or {"by_design": "<reason>"}, and a
     non-null side carries none (a landed feature turns its exemption stale and the gate red);
  5. the .pyi files parse;
  6. the table marks exactly the positions wit/ types as property-value (value_params, value_return,
     value_fields), and each is typed with the tier's value alias (value_types), never a plain string;
     a return may also be a record of the same file whose fields are such values or the list tooLarge;
     neither stub still says property values are strings;
  7. the web-platform globals (sdk/bindings.json "web") are declared by sdk/js/restact-web.d.ts and
     by nothing else, every one is in the runner's PINNED_GLOBALS, and the list is exactly what
     web/mod.rs registers lazily, plus `self`, plus the names the engine itself provides ("engine").

JS names are `fn` or `ns.member` (globals `log`, `obj.getAt`); Python the same with snake_case.
Type files: sdk/js/restact.d.ts, sdk/js/restact-web.d.ts, sdk/python/restact.pyi, sdk/python/__builtins__.pyi.

Usage: check-verb-types.py [REPO_ROOT]    (default: the repo this script lives in)
Exit 0 = in parity, 1 = drift (one FAIL line each), 2 = the gate could not run.
Self-test: scripts/check-verb-types-test.sh. Run via `make check-verb-types`.
"""
import ast
import json
import os
import re
import sys

NAMESPACES = ("obj", "caller", "llm", "console", "request", "response")  # globals that are objects, not functions
# namespace -> the variable its builder in the JS runner fills
JS_RECEIVERS = {"obj": "obj", "caller": "caller", "llm": "llm_obj", "console": "console",
                "request": "request_obj", "response": "response_obj"}
JS_ENTRY = {"invoke", "handle"}  # the entry point the author defines
TYPING_MODULES = {"typing", "typing_extensions", "__future__"}


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def strip_c_comments(t):
    t = re.sub(r"/\*.*?\*/", "", t, flags=re.S)
    return re.sub(r"//[^\n]*", "", t)


def match_brace(t, i, o="{", c="}"):
    """t[i] == o; return the index of the matching close."""
    d = 0
    for j in range(i, len(t)):
        if t[j] == o:
            d += 1
        elif t[j] == c:
            d -= 1
            if d == 0:
                return j
    return len(t)


# ---- WIT -------------------------------------------------------------------------------------

VALUE_WIT = "property-value"  # the WIT variant the runners carry as a typed value


def wit_surface(root):
    """({iface.func: (value parameter names, returns a value)}, {(record, field)} carrying a value), from the imported interfaces."""
    texts = []
    wd = os.path.join(root, "wit")
    for n in sorted(os.listdir(wd)):
        if n.endswith(".wit"):
            texts.append(strip_c_comments(read(os.path.join(wd, n))))
    imported = set()
    for t in texts:
        imported |= set(re.findall(r"\bimport\s+([\w-]+)\s*;", t))
    funcs, fields = {}, set()
    for t in texts:
        for m in re.finditer(r"\binterface\s+([\w-]+)\s*\{", t):
            if m.group(1) not in imported:
                continue
            end = match_brace(t, m.end() - 1)
            body = t[m.end():end]
            for fm in re.finditer(r"^\s*([\w-]+)\s*:\s*func\s*\(", body, flags=re.M):
                close = match_brace(body, fm.end() - 1, "(", ")")
                semi = body.find(";", close)
                ret = body[close + 1:semi if semi >= 0 else len(body)]
                params = [p.partition(":") for p in split_top(body[fm.end():close])]
                funcs[f"{m.group(1)}.{fm.group(1)}"] = (
                    sorted(n.strip() for n, _, ty in params if VALUE_WIT in ty), VALUE_WIT in ret)
            for rm in re.finditer(r"\brecord\s+([\w-]+)\s*\{", body):
                rend = match_brace(body, rm.end() - 1)
                for fld in split_top(body[rm.end():rend]):
                    n, _, ty = fld.partition(":")
                    if VALUE_WIT in ty:
                        fields.add((rm.group(1), n.strip()))
    return funcs, fields


# ---- TypeScript declarations -----------------------------------------------------------------

def flatten(body):
    """Blank everything nested inside (), {} and [] so only depth-1 member heads remain."""
    out, d = [], 0
    for ch in body:
        if ch in "({[":
            if d == 0:
                out.append(ch)
            d += 1
        elif ch in ")}]":
            d -= 1
            if d == 0:
                out.append(ch)
        elif d == 0:
            out.append(ch)
    return "".join(out)


def ts_members(body):
    flat = flatten(body)
    return set(re.findall(r"(?:^|[;,{\n])\s*(?:readonly\s+|static\s+)?(\w+)\s*\??\s*[(:<]", flat))


def js_declared(text):
    """Return (names, problems): the globals and members a .d.ts declares, and shapes it cannot read."""
    t = strip_c_comments(text)
    problems = []
    ifaces = {}  # name -> (body, [bases])
    for m in re.finditer(r"\binterface\s+(\w+)(?:\s+extends\s+([\w.,\s<>]+?))?\s*\{", t):
        bases = re.findall(r"\w+", re.sub(r"<[^>]*>", "", m.group(2) or ""))
        ifaces[m.group(1)] = (t[m.end():match_brace(t, m.end() - 1)], bases)
    for m in re.finditer(r"\btype\s+(\w+)\s*=\s*\{", t):
        ifaces[m.group(1)] = (t[m.end():match_brace(t, m.end() - 1)], [])

    def members(name, seen=()):
        if name not in ifaces or name in seen:
            return set()
        body, bases = ifaces[name]
        out = ts_members(body)
        for b in bases:
            out |= members(b, seen + (name,))
        return out

    names = set()
    if re.search(r"\bdeclare\s+(?:global|module|namespace\s+\w+\.)", t) or re.search(r"^\s*export\b", t, flags=re.M):
        problems.append("`declare global`, `declare module`, dotted namespaces and `export` are not read by the gate; use plain top-level declarations")
    for m in re.finditer(r"\bdeclare\s+(?:abstract\s+)?(?:function|class|enum)\s+(\w+)", t):
        names.add(m.group(1))
    for m in re.finditer(r"\bdeclare\s+namespace\s+(\w+)\s*\{", t):
        body = t[m.end():match_brace(t, m.end() - 1)]
        for k in re.findall(r"\b(?:function|const|let|var|class)\s+(\w+)", body):
            names.add(f"{m.group(1)}.{k}")
    for m in re.finditer(r"\bdeclare\s+(?:const|let|var)\s+(\w+)\s*(?::\s*(\{|\w+))?", t):
        name, ty = m.group(1), m.group(2)
        if ty == "{":
            body = t[m.start(2) + 1:match_brace(t, m.start(2))]
            ms = ts_members(body)
        elif ty:
            ms = members(ty)
        else:
            ms = set()
        if ms:
            names |= {f"{name}.{k}" for k in ms}
        else:
            names.add(name)
    return {n for n in names if n not in JS_ENTRY}, problems


# ---- Python stubs ----------------------------------------------------------------------------

def public(n):
    return not n.startswith("_")


def flat(stmts):
    """Statements with if/try/with blocks expanded, so a conditional declaration still counts."""
    for s in stmts:
        if isinstance(s, ast.If):
            yield from flat(s.body)
            yield from flat(s.orelse)
        elif isinstance(s, ast.Try):
            yield from flat(s.body)
            for h in s.handlers:
                yield from flat(h.body)
            yield from flat(s.orelse)
            yield from flat(s.finalbody)
        elif isinstance(s, ast.With):
            yield from flat(s.body)
        else:
            yield s


def py_class_members(cls, classes, seen=()):
    out = set()
    for s in flat(cls.body):
        if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(s.name):
            out.add(s.name)
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name) and public(s.target.id):
            out.add(s.target.id)
        elif isinstance(s, ast.Assign):
            out |= {x.id for x in s.targets if isinstance(x, ast.Name) and public(x.id)}
    for b in cls.bases:
        bn = b.id if isinstance(b, ast.Name) else (b.value if isinstance(b, ast.Constant) else None)
        if bn in classes and bn not in seen:
            out |= py_class_members(classes[bn], classes, seen + (cls.name,))
    return out


def ann_name(a):
    if isinstance(a, ast.Name):
        return a.id
    if isinstance(a, ast.Constant) and isinstance(a.value, str):
        return a.value
    return None


def py_declared(tree):
    body = list(flat(tree.body))
    classes = {s.name: s for s in body if isinstance(s, ast.ClassDef)}
    names, bound = set(), set()

    def bind(var, cn):
        bound.add(cn)
        ms = py_class_members(classes[cn], classes)
        names.update({f"{var}.{m}" for m in ms} if ms else {var})

    for s in body:
        if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(s.name):
            names.add(s.name)
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name) and public(s.target.id):
            cn = ann_name(s.annotation)
            if cn in classes:
                bind(s.target.id, cn)
            else:
                names.add(s.target.id)
        elif isinstance(s, ast.Assign):
            for x in s.targets:
                if isinstance(x, ast.Name) and public(x.id):
                    cn = s.value.func.id if isinstance(s.value, ast.Call) and isinstance(s.value.func, ast.Name) else None
                    if cn in classes:
                        bind(x.id, cn)
                    else:
                        names.add(x.id)
    for cn, c in classes.items():  # `class obj:` standing for the global itself
        if cn in NAMESPACES and cn not in bound:
            names |= {f"{cn}.{m}" for m in py_class_members(c, classes)}
    return names


def py_toplevel(tree):
    """Public names a stub defines or re-exports at module level (classes excluded)."""
    out, imported_from_restact = set(), set()
    for s in flat(tree.body):
        if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(s.name):
            out.add(s.name)
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name) and public(s.target.id):
            out.add(s.target.id)
        elif isinstance(s, ast.Assign):
            out |= {x.id for x in s.targets if isinstance(x, ast.Name) and public(x.id)}
        elif isinstance(s, ast.ImportFrom):
            mod = (s.module or "").split(".")[0]
            if mod in TYPING_MODULES:
                continue
            for a in s.names:
                n = a.asname or a.name
                if public(n):
                    out.add(n)
                    if (s.module or "") == "restact":
                        imported_from_restact.add((a.name, n))
        elif isinstance(s, ast.Import):
            for a in s.names:
                n = a.asname or a.name.split(".")[0]
                if public(n) and a.name.split(".")[0] not in TYPING_MODULES:
                    out.add(n)
    return out, imported_from_restact


def py_all_toplevel(tree):
    out = set()
    for s in flat(tree.body):
        if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            out.add(s.name)
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name):
            out.add(s.target.id)
        elif isinstance(s, ast.Assign):
            out |= {x.id for x in s.targets if isinstance(x, ast.Name)}
    return out


# ---- runners ---------------------------------------------------------------------------------

def rust_fn_body(src, name):
    """The text from a top-level fn's name to its closing brace, without comments, or None."""
    m = re.search(rf"^(?:pub(?:\([^)]*\))?\s+)?fn\s+{name}\b", src, flags=re.M)
    if not m:
        return None
    end = re.search(r"^\}", src[m.end():], flags=re.M)
    return strip_c_comments(src[m.end():m.end() + end.start()] if end else src[m.end():])


def js_installed(src):
    """Return (installed, namespaces, problems) for the HOST_GLOBALS registry, or None if it or install_globals is absent.

    A `Lazy { name: c"x", init: f }` entry installs x. The builder of a namespace adds its members with
    `member(&<obj>, "literal", ..)` and returns that object. Any other use of the object (a `.set(` or `.prop(`, a computed
    member name, a helper that receives it) is reported as a problem rather than silently missed."""
    reg = re.search(r"\bstatic\s+HOST_GLOBALS\s*:[^=]*=\s*\[(.*?)^\];", src, flags=re.S | re.M)
    install = rust_fn_body(src, "install_globals")
    if not reg or install is None:
        return None
    out, spaces, problems = set(), {}, []
    if not re.search(r"\blazy::define\(\s*ctx\s*,\s*&HOST_GLOBALS\b", install):
        problems.append("install_globals does not define HOST_GLOBALS")
    if len(re.findall(r"\blazy::define\b", install)) > 1:
        problems.append("install_globals defines another registry beside HOST_GLOBALS")
    for u in sorted(set(re.findall(r"\.\s*(?:set|prop)\s*\(|\bglobals\s*\(|\bmember\s*\(", install))):
        problems.append(f"install_globals uses `{u}`: a host global goes into HOST_GLOBALS")
    entry = r"\bLazy\s*\{\s*name:\s*c\"(\w+)\"\s*,\s*init:\s*(\w+)\s*,?\s*\}"
    entries = strip_c_comments(reg.group(1))
    if re.sub(entry, "", entries).strip(" \n,"):
        problems.append("HOST_GLOBALS has an entry in a form the gate cannot read (only Lazy { name: c\"literal\", init: builder })")
    owner = {recv: ns for ns, recv in JS_RECEIVERS.items()}
    for name, builder in re.findall(entry, entries):
        body = rust_fn_body(src, builder)
        if body is None:
            problems.append(f"HOST_GLOBALS builds {name} with {builder}, which is not a function of this file")
            continue
        returned = re.search(r"\bOk\((\w+)\.into_value\(\)\)\s*$", body)
        recv = JS_RECEIVERS.get(name)
        if recv is None:
            out.add(name)
            if re.search(r"\bmember\s*\(", body):
                problems.append(f"{builder} gives {name} members, but it is not a namespace the gate knows")
            continue
        if not returned or returned.group(1) != recv:
            got = returned.group(1) if returned else "something the gate cannot read"
            problems.append(f"HOST_GLOBALS publishes {name} from {owner.get(got, got)}, not its own object")
            continue
        spaces[name] = recv
        for other in sorted(set(re.findall(r"\bmember\(\s*&?\s*(\w+)", body)) - {recv}):
            problems.append(f"{builder} gives members to `{other}`, not to {name}'s own object")
        added = rf"\bmember\(\s*&{recv}\s*,\s*\"(\w+)\""
        out |= {f"{name}.{m}" for m in re.findall(added, body)}
        # whatever is left of the object's uses after the understood forms are removed is unreadable
        rest = re.sub(added, "", body)
        rest = re.sub(rf"\blet\s+(?:mut\s+)?{recv}\b|\bOk\({recv}\.into_value\(\)\)\s*$", "", rest)
        rest = re.sub(r"\"(?:[^\"\\\n]|\\.)*\"", '""', rest)
        for u in sorted(set(re.findall(rf"\b{recv}\b\s*(\.\s*\w+|[,)\n;(]|$)", rest))):
            problems.append(f"{builder} uses `{recv}{u.strip()}` in a form the gate cannot read "
                            "(only `member(&<obj>, \"literal\", ..)` registrations are understood)")
    return out, spaces, problems


def py_arms(src):
    """(names, problems) of the `dispatch` match, or None without one. A name is as in sdk/bindings.json:
    `log` for an arm guarded by `bare`, `obj.get` for one guarded by `on(OBJ_INSTANCE)`."""
    f = re.search(r"\bfn\s+dispatch\s*\((.*?)^\}", src, flags=re.M | re.S)
    body = f.group(1) if f else ""
    d = re.search(r"^( *)(?:\S.*)?\bmatch\s+function_name\s*\{\n(.*?)^\1\}", body, flags=re.M | re.S)
    if not d:
        return None
    # one level inside the match is an arm; a deeper line is an arm's body
    arm = d.group(1) + "    "
    names, problems = set(), []
    count = len(re.findall(r"\bmatch\s+function_name\b", body))
    if count > 1:
        problems.append(f"dispatch matches function_name {count} times; the gate reads one match")
    for name in sorted(set(re.findall(rf"^{arm}([a-z]\w*)\b[^\n]*=>", d.group(2), flags=re.M))):
        if re.search(rf"\bmatch\s+{name}\b", d.group(2)):
            problems.append(f"dispatch matches {name}, the function name, inside an arm; give each name its own arm")
    for line in d.group(2).splitlines():
        l = line.strip()
        if not line.startswith((arm + '"', arm + "|")):
            if re.match(r"[\"|].*\bif\s+(?:bare\b|on\()", l):
                problems.append(f"dispatch arm is not at the arm indent: {l}")
            continue
        if "=>" not in l:
            problems.append(f"dispatch arm pattern is split across lines, keep it on one line: {l}")
            continue
        pat, _, guard = l.split("=>", 1)[0].strip().partition(" if ")
        fns = re.findall(r"\"([^\"]*)\"", pat)
        problems += [f"dispatch arm {n} is not a plain name" for n in fns if not re.fullmatch(r"\w+", n)]
        on = re.fullmatch(r"on\((\w+)_INSTANCE\)", guard)
        if guard == "bare":
            names.update(fns)
        elif on:
            names.update(f"{on.group(1).lower()}.{n}" for n in fns)
        elif not guard:
            problems.append(f"dispatch arm for {', '.join(fns)} has no receiver guard, so it answers a bare call "
                            "and a method call on any object")
        else:
            problems.append(f"dispatch arm for {', '.join(fns)} has a guard the gate cannot read: {guard}")
    return names, problems


def py_installed(src):
    m = re.search(r"\bEXTERNALS\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\]", src, flags=re.S)
    if not m:
        return None
    ext = set(re.findall(r"\"(\w+)\"", m.group(1)))
    arms = py_arms(src)
    if arms is None:
        return None
    spaces = set(re.findall(r"\blookup\.name\s*==\s*\"(\w+)\"", src))
    return ext, arms, spaces


# ---- value types -----------------------------------------------------------------------------

STALE_VALUES_CLAIM = re.compile(r"Property values\b[^.]*\bare\s+strings?\b(?!\s+or\b)", re.I | re.S)


def split_top(s):
    """Split on commas outside any bracket pair."""
    out, d, cur = [], 0, []
    for ch in s:
        if ch in "([{<":
            d += 1
        elif ch in ")]}>":
            d -= 1
        if ch == "," and d == 0:
            out.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
    if "".join(cur).strip():
        out.append("".join(cur))
    return out


def read_type(t, i):
    """The type expression that starts at t[i]: up to a ;, , or newline outside brackets."""
    d, j = 0, i
    while j < len(t):
        ch = t[j]
        if ch in "([{<":
            d += 1
        elif ch in ")]}>":
            if d == 0:
                break
            d -= 1
        elif d == 0 and ch == "\n":
            # a union continued on the next line (a leading or trailing | or &) is one type
            before, after = t[i:j].rstrip()[-1:], t[j + 1:].lstrip()[:1]
            if before not in ("|", "&") and after not in ("|", "&"):
                break
        elif d == 0 and ch in ";,":
            break
        j += 1
    return t[i:j].strip()


def value_type_problem(text, alias, strip_key):
    """None when text names the alias and no plain string; else why not."""
    toks = set(re.findall(r"[A-Za-z_]\w*", strip_key(text)))
    if alias not in toks:
        return f"is typed `{text or 'nothing'}`, not the {alias} type"
    if toks & {"string", "str"}:
        return f"is typed `{text}`, which still allows a plain string"
    return None


def js_strip_key(t):
    return re.sub(r"\[\s*\w+\s*:\s*string\s*\]", "", t)


def py_strip_key(t):
    return re.sub(r"^(?:dict|Dict|Mapping)\[\s*str\s*,", "", t.strip())


def js_ifaces(t):
    out = {}
    for m in re.finditer(r"\binterface\s+(\w+)(?:\s+extends\s+([\w.,\s<>]+?))?\s*\{", t):
        bases = re.findall(r"\w+", re.sub(r"<[^>]*>", "", m.group(2) or ""))
        out[m.group(1)] = (t[m.end():match_brace(t, m.end() - 1)], bases)
    for m in re.finditer(r"\btype\s+(\w+)\s*=\s*\{", t):
        out[m.group(1)] = (t[m.end():match_brace(t, m.end() - 1)], [])
    return out


def js_bodies(t, ns, ifaces):
    """Member-list bodies a global ns is declared with (namespace, inline literal, or named interface)."""
    out = []

    def of(name, seen=()):
        if name in ifaces and name not in seen:
            body, bases = ifaces[name]
            out.append(body)
            for b in bases:
                of(b, seen + (name,))

    for m in re.finditer(r"\bdeclare\s+namespace\s+%s\s*\{" % re.escape(ns), t):
        out.append(t[m.end():match_brace(t, m.end() - 1)])
    for m in re.finditer(r"\bdeclare\s+(?:const|let|var)\s+%s\s*:\s*(\{|\w+)" % re.escape(ns), t):
        if m.group(1) == "{":
            out.append(t[m.start(1) + 1:match_brace(t, m.start(1))])
        else:
            of(m.group(1))
    return out


def js_signatures(text, dotted):
    """[(params {name: type}, return type)] for each declaration of a dotted global member."""
    t = strip_c_comments(text)
    ns, _, member = dotted.partition(".")
    out = []
    for body in js_bodies(t, ns, js_ifaces(t)):
        for m in re.finditer(r"(?<![\w.])(?:function\s+)?%s\s*\??\s*\(" % re.escape(member), body):
            if sum(body[:m.start()].count(c) - body[:m.start()].count(x) for c, x in ("{}", "()", "[]")) != 0:
                continue
            close = match_brace(body, m.end() - 1, "(", ")")
            params = {}
            for p in split_top(body[m.end():close]):
                pm = re.match(r"\s*(?:\.\.\.)?(\w+)\s*\??\s*:\s*(.*)$", p, flags=re.S)
                if pm:
                    params[pm.group(1)] = pm.group(2).strip()
            rm = re.match(r"\s*:\s*", body[close + 1:])
            ret = read_type(body, close + 1 + rm.end()) if rm else ""
            out.append((params, ret))
    return out


def js_field_type(text, dotted):
    t = strip_c_comments(text)
    iface, _, field = dotted.partition(".")
    if iface not in js_ifaces(t):
        return None
    body = js_ifaces(t)[iface][0]
    m = re.search(r"(?:^|[;,{\n])\s*(?:readonly\s+)?%s\s*\??\s*:\s*" % re.escape(field), body)
    return read_type(body, m.end()) if m else None


def js_alias_problem(text, alias):
    t = strip_c_comments(text)
    m = re.search(r"\btype\s+%s\b\s*=\s*" % re.escape(alias), t)
    if not m:
        return f"does not declare the {alias} type (sdk/bindings.json value_types)"
    d, j = 0, m.end()
    while j < len(t) and not (t[j] == ";" and d == 0):
        d += (t[j] in "([{<") - (t[j] in ")]}>")
        j += 1
    if "number" not in re.findall(r"\w+", t[m.end():j]):
        return f"declares {alias} without a number member, so it is not a JSON value type"
    return None


def ann_text(a):
    if a is None:
        return ""
    if isinstance(a, ast.Constant) and isinstance(a.value, str):
        return a.value
    return ast.unparse(a)


def py_class_of(tree, ns):
    """The class a global ns is bound to (annotated, assigned from a call, or named ns itself)."""
    body = list(flat(tree.body))
    classes = {s.name: s for s in body if isinstance(s, ast.ClassDef)}
    for s in body:
        if isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name) and s.target.id == ns:
            return classes.get(ann_name(s.annotation)), classes
        if isinstance(s, ast.Assign) and any(isinstance(x, ast.Name) and x.id == ns for x in s.targets):
            f = s.value.func if isinstance(s.value, ast.Call) else None
            return classes.get(f.id if isinstance(f, ast.Name) else None), classes
    return classes.get(ns), classes


def py_signatures(tree, dotted):
    ns, _, member = dotted.partition(".")
    cls, classes = py_class_of(tree, ns)
    out, todo, seen = [], [cls] if cls else [], set()
    while todo:
        c = todo.pop()
        if c.name in seen:
            continue
        seen.add(c.name)
        for s in flat(c.body):
            if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef)) and s.name == member:
                a = s.args
                names = [x for x in a.posonlyargs + a.args + a.kwonlyargs][1:]
                out.append(({x.arg: ann_text(x.annotation) for x in names}, ann_text(s.returns)))
        for b in c.bases:
            if isinstance(b, ast.Name) and b.id in classes:
                todo.append(classes[b.id])
    return out


def py_field_type(tree, dotted):
    cname, _, field = dotted.partition(".")
    for s in flat(tree.body):
        if isinstance(s, ast.ClassDef) and s.name == cname:
            for x in flat(s.body):
                if isinstance(x, ast.AnnAssign) and isinstance(x.target, ast.Name) and x.target.id == field:
                    return ann_text(x.annotation)
    return None


def py_alias_problem(tree, alias):
    for s in flat(tree.body):
        val = None
        if isinstance(s, ast.Assign) and any(isinstance(x, ast.Name) and x.id == alias for x in s.targets):
            val = s.value
        elif isinstance(s, ast.AnnAssign) and isinstance(s.target, ast.Name) and s.target.id == alias:
            val = s.value
        elif type(s).__name__ == "TypeAlias" and getattr(s.name, "id", None) == alias:
            val = s.value
        if val is not None:
            if "int" not in re.findall(r"\w+", ast.unparse(val)):
                return f"declares {alias} without an int member, so it is not a JSON value type"
            return None
    return f"does not declare the {alias} type (sdk/bindings.json value_types)"


def js_record(text, name):
    """{field: type} of an interface declared once, with plain fields and no base, else None."""
    t = strip_c_comments(text)
    m = re.search(r"\binterface\s+%s\s*\{" % re.escape(name), t)
    if not m or len(re.findall(r"\b(?:interface|class|type|enum)\s+%s\b" % re.escape(name), t)) != 1:
        return None
    body, fields, i = t[m.end():match_brace(t, m.end() - 1)], {}, 0
    while body[i:].strip(" \n\t;,"):
        f = re.compile(r"[\s;,]*(?:readonly\s+)?(\w+)\s*\??\s*:\s*").match(body, i)
        ty = read_type(body, f.end()) if f else ""
        if not ty or f.group(1) in fields:
            return None
        fields[f.group(1)] = ty
        i = body.index(ty, f.end()) + len(ty)
    return fields


def py_record(tree, name):
    """{field: type} of a class declared once, with plain fields and no base, else None."""
    found = [s for s in ast.walk(tree) if isinstance(s, ast.ClassDef) and s.name == name]
    if len(found) != 1 or found[0].bases:
        return None
    fields = [x for x in found[0].body if not (isinstance(x, ast.Expr) and isinstance(x.value, ast.Constant))]
    if not all(isinstance(x, ast.AnnAssign) and isinstance(x.target, ast.Name) for x in fields):
        return None
    types = {x.target.id: ann_text(x.annotation) for x in fields}
    return types if len(types) == len(fields) else None


NAME_LISTS = {"tooLarge": "string[]", "too_large": "list[str]"}  # fields that hold names, not values


def return_type_problem(text, alias, strip_key, record):
    """value_type_problem, or for a record of the same file: each field but a NAME_LISTS one is a value, one at least."""
    fields = record(text)
    values = {f: ty for f, ty in (fields or {}).items() if NAME_LISTS.get(f) != ty}
    if not values:
        return value_type_problem(text, alias, strip_key)
    for f, ty in sorted(values.items()):
        why = value_type_problem(ty, alias, strip_key)
        if why:
            return f"is typed `{text}`, whose field `{f}` {why}"
    return None


def check_value_types(funcs, fields, vtypes, dts, pyi_tree, pyi_text, fail):
    """Every position the table marks as a property value is typed with the tier's value alias."""
    for side, label, strip_key in (("js", "restact.d.ts", js_strip_key), ("py", "restact.pyi", py_strip_key)):
        if side == "js" and dts is None or side == "py" and pyi_tree is None:
            continue
        alias = vtypes[side]
        prob = js_alias_problem(dts, alias) if side == "js" else py_alias_problem(pyi_tree, alias)
        if prob:
            fail(f"{label} {prob}")
        for k, row in sorted(funcs.items()):
            name = row.get(side)
            if name is None or not (row.get("value_params") or row.get("value_return")):
                continue
            sigs = js_signatures(dts, name) if side == "js" else py_signatures(pyi_tree, name)
            if not sigs:
                fail(f"{label}: cannot find the signature of {name} to check its value types")
            for params, ret in sigs:
                for p in row.get("value_params", []):
                    if p not in params:
                        fail(f"{label}: {name} has no parameter `{p}` (sdk/bindings.json value_params of {k})")
                        continue
                    why = value_type_problem(params[p], alias, strip_key)
                    if why:
                        fail(f"{label}: {name} parameter `{p}` {why}")
                if row.get("value_return"):
                    record = (lambda n: js_record(dts, n)) if side == "js" else (lambda n: py_record(pyi_tree, n))
                    why = return_type_problem(ret, alias, strip_key, record)
                    if why:
                        fail(f"{label}: {name} return {why}")
        for fld in fields:
            name = fld[side]
            ty = js_field_type(dts, name) if side == "js" else py_field_type(pyi_tree, name)
            if ty is None:
                fail(f"{label}: cannot find the field {name} to check its value type")
                continue
            why = value_type_problem(ty, alias, strip_key)
            if why:
                fail(f"{label}: {name} {why}")
    for text, label in ((dts, "restact.d.ts"), (pyi_text, "restact.pyi")):
        if text is not None and STALE_VALUES_CLAIM.search(text):
            fail(f"{label} still says property values are strings")


# ---- web globals -----------------------------------------------------------------------------

def pinned_globals(src):
    """The names of the runner's PINNED_GLOBALS list (the verb-visible globals test), or None."""
    m = re.search(r"\bconst\s+PINNED_GLOBALS\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\]\s*;", strip_c_comments(src), flags=re.S)
    return set(re.findall(r"\"(\w+)\"", m.group(1))) if m else None


def web_registered(src):
    """(lazy names, whether `self` is installed) from web/mod.rs: the `Lazy { name: c"X", .. }` entries and the `self` property."""
    src = strip_c_comments(src)
    return set(re.findall(r"\bname\s*:\s*c\"(\w+)\"", src)), bool(re.search(r"\.prop\(\s*\"self\"", src))


def check_web(root, web, fail, need):
    """The web list against its type file, the pinned globals and the runner's registry; None when the gate cannot run."""
    wjs, weng = set(web["js"]), set(web["engine"])
    for n in sorted(weng - wjs):
        fail(f"web engine list names {n}, which the web list does not")
    wts = need("sdk/js/restact-web.d.ts", "JavaScript web types")
    if wts is not None:
        got, probs = js_declared(wts)
        for pr in probs:
            fail(f"restact-web.d.ts: {pr}")
        got = {n.split(".")[0] for n in got}  # a member of a declared global is not a name of its own
        for n in sorted(wjs - got):
            fail(f"restact-web.d.ts does not declare {n}")
        for n in sorted(got - wjs):
            fail(f"restact-web.d.ts declares {n}, which sdk/bindings.json does not list under web")
    lib = need("examples/js-runner/src/lib.rs", "JS runner")
    if lib is not None:
        pins = pinned_globals(lib)
        if pins is None:
            print("check-verb-types: cannot run: examples/js-runner/src/lib.rs: PINNED_GLOBALS not found", file=sys.stderr)
            return None
        for n in sorted(wjs - pins):
            fail(f"web global {n} is not in PINNED_GLOBALS (examples/js-runner/src/lib.rs)")
    mod = need("examples/js-runner/src/web/mod.rs", "the web globals' registry")
    if mod is not None:
        lazy, has_self = web_registered(mod)
        for n in sorted(lazy - wjs):
            fail(f"web/mod.rs registers {n}, which sdk/bindings.json does not list under web")
        if has_self and "self" not in wjs:
            fail("web/mod.rs installs self, which sdk/bindings.json does not list under web")
        if "self" in wjs and not has_self:
            fail("web/mod.rs does not install self, which the web list names")
        for n in sorted(weng & lazy):
            fail(f"web engine list names {n}, which web/mod.rs registers")
        for n in sorted(wjs - lazy - weng - {"self"}):
            fail(f"web list names {n}, which web/mod.rs does not register and the engine list does not name")
    return True


# ---- the gate --------------------------------------------------------------------------------

def run(root):
    fails = []
    fail = fails.append
    try:
        table = json.loads(read(os.path.join(root, "sdk", "bindings.json")))
        if type(table.get("version")) is not int or table["version"] != 1:
            raise ValueError(f"sdk/bindings.json version is {table.get('version')!r}, this gate reads version 1")
        funcs = table["functions"]
        extras = table.get("extras", {})
        vtypes = table["value_types"]
        fields = table.get("value_fields", [])
        if not all(isinstance(vtypes.get(s), str) for s in ("js", "py")):
            raise ValueError("sdk/bindings.json value_types needs a js and a py type name")
        web = table["web"]
        if not all(isinstance(web.get(k), list) and all(isinstance(n, str) for n in web[k]) for k in ("js", "engine")):
            raise ValueError("sdk/bindings.json web needs a js and an engine list of names")
        wit_funcs, wit_fields = wit_surface(root)
        wit = set(wit_funcs)
    except (OSError, ValueError, KeyError, AttributeError) as e:
        print(f"check-verb-types: cannot run: {e}", file=sys.stderr)
        return 2

    # 1 + 4: table against WIT, exemptions
    for f in sorted(wit - set(funcs)):
        fail(f"wit function {f} has no row in sdk/bindings.json")
    for f in sorted(set(funcs) - wit):
        fail(f"sdk/bindings.json row {f} names no guest-imported wit function")
    # the value positions come from the WIT, so deleting a table entry cannot silence the type check
    for k, row in sorted(funcs.items()):
        if k not in wit_funcs:
            continue
        wp, wr = wit_funcs[k]
        if sorted(row.get("value_params", [])) != wp:
            fail(f"sdk/bindings.json row {k}: value_params is {row.get('value_params', [])}, but wit carries {wp} as property-value")
        if bool(row.get("value_return")) != wr:
            fail(f"sdk/bindings.json row {k}: value_return is {bool(row.get('value_return'))}, but wit says {wr}")
    camel = lambda s: re.sub(r"-(\w)", lambda m: m.group(1).upper(), s)
    for side, conv in (("js", camel), ("py", lambda s: s.replace("-", "_"))):
        have = sorted(str(f.get(side, "")).rpartition(".")[2] for f in fields)
        need_ = sorted(conv(n) for _, n in wit_fields)
        if have != need_:
            fail(f"sdk/bindings.json value_fields ({side}) lists {have}, but wit carries {need_} as property-value")
    want = {"js": set(extras.get("js", [])), "py": set(extras.get("py", []))}
    for k, row in sorted(funcs.items()):
        ex = row.get("exempt", {})
        for side in ("js", "py"):
            name, e = row.get(side), ex.get(side)
            if name is None:
                if not e:
                    fail(f"{k}: {side} is null with no exemption")
                elif not (isinstance(e.get("issue"), int) and not isinstance(e.get("issue"), bool)
                          or (isinstance(e.get("by_design"), str) and e["by_design"].strip())):
                    fail(f"{k}: {side} exemption needs an integer issue or a by_design reason")
            else:
                want[side].add(name)
                if e:
                    fail(f"{k}: {side} is bound to {name} but still carries an exemption (stale)")

    def need(path, label):
        p = os.path.join(root, path)
        if not os.path.exists(p):
            fail(f"{path} is missing ({label})")
            return None
        return read(p)

    # 2 + 3: JS tier
    dts = need("sdk/js/restact.d.ts", "JavaScript types")
    if dts is not None:
        got, probs = js_declared(dts)
        if not re.search(r"\bhandle\s*\(", dts):
            fail("restact.d.ts does not document handle(input), the entry point of an HTTP verb (ADR-0161 D16)")
        for pr in probs:
            fail(f"restact.d.ts: {pr}")
        for n in sorted(want["js"] - got):
            fail(f"restact.d.ts does not declare {n}")
        for n in sorted(got - want["js"]):
            fail(f"restact.d.ts declares {n}, which sdk/bindings.json does not list")
    jsrc = need("examples/js-runner/src/lib.rs", "JS runner")
    if jsrc is not None:
        res = js_installed(jsrc)
        if res is None:
            print("check-verb-types: cannot run: examples/js-runner/src/lib.rs: install_globals or HOST_GLOBALS not found", file=sys.stderr)
            return 2
        inst, spaces, probs = res
        for pr in probs:
            fail(f"js-runner: {pr}")
        for n in sorted(want["js"] - inst):
            fail(f"js-runner does not install {n}")
        for n in sorted(inst - want["js"]):
            fail(f"js-runner installs {n}, which sdk/bindings.json does not list")
        for ns in sorted({n.split(".")[0] for n in want["js"] if "." in n}):
            if ns not in spaces:
                fail(f"js-runner never publishes the {ns} global (no HOST_GLOBALS entry)")

    # 7: web-platform globals
    if check_web(root, web, fail, need) is None:
        return 2

    # 2 + 3 + 5: Python tier
    trees = {}
    for path, label in (("sdk/python/restact.pyi", "Python types"), ("sdk/python/__builtins__.pyi", "Python builtins stub")):
        t = need(path, label)
        if t is None:
            continue
        try:
            trees[path] = ast.parse(t)
        except SyntaxError as e:
            fail(f"{path} does not parse: {e}")
    pyi = trees.get("sdk/python/restact.pyi")
    if pyi is not None:
        got = py_declared(pyi) - {vtypes["py"]}
        for n in sorted(want["py"] - got):
            fail(f"restact.pyi does not declare {n}")
        for n in sorted(got - want["py"]):
            fail(f"restact.pyi declares {n}, which sdk/bindings.json does not list")
    bi = trees.get("sdk/python/__builtins__.pyi")
    if bi is not None:
        tops = {n.split(".")[0] for n in want["py"]}
        got, from_restact = py_toplevel(bi)
        for n in sorted(tops - got):
            fail(f"__builtins__.pyi does not provide the global {n}")
        for n in sorted(got - tops):
            fail(f"__builtins__.pyi provides {n}, which sdk/bindings.json does not list")
        if pyi is not None:
            have = py_all_toplevel(pyi)
            for orig, _ in sorted(from_restact):
                if orig not in have:
                    fail(f"__builtins__.pyi imports {orig} from restact, which restact.pyi does not define")
    psrc = need("examples/py-runner/src/lib.rs", "Python runner")
    if psrc is not None:
        r = py_installed(psrc)
        if r is None:
            print("check-verb-types: cannot run: examples/py-runner/src/lib.rs: EXTERNALS or dispatch not found", file=sys.stderr)
            return 2
        ext, (arms, arm_probs), spaces = r
        for pr in arm_probs:
            fail(f"py-runner: {pr}")
        funcs_py = {n for n in want["py"] if "." not in n}
        spaces_py = {n.split(".")[0] for n in want["py"] if "." in n}
        for n in sorted(funcs_py - ext):
            fail(f"py-runner EXTERNALS lacks {n}")
        for n in sorted(ext - funcs_py):
            fail(f"py-runner EXTERNALS has {n}, which sdk/bindings.json does not list")
        for n in sorted(set(want["py"]) - arms):
            fail(f"py-runner dispatch has no arm for {n}")
        for n in sorted(arms - set(want["py"])):
            fail(f"py-runner dispatch has an arm for {n}, which sdk/bindings.json does not list")
        for n in sorted(spaces_py - spaces):
            fail(f"py-runner does not bind the {n} global")
        for n in sorted(spaces - spaces_py):
            fail(f"py-runner binds the {n} global, which sdk/bindings.json does not list")
    pyi_text = None if "sdk/python/restact.pyi" not in trees else read(os.path.join(root, "sdk", "python", "restact.pyi"))
    check_value_types(funcs, fields, vtypes, dts, pyi, pyi_text, fail)
    for f in fails:
        print(f"FAIL: {f}")
    if fails:
        print(f"check-verb-types: {len(fails)} drift(s)", file=sys.stderr)
        return 1
    print("check-verb-types: ok")
    return 0


if __name__ == "__main__":
    root = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    sys.exit(run(root))
