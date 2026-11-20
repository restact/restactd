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
  5. the .pyi files parse.

JS names are `fn` or `ns.member` (globals `log`, `obj.getAt`); Python the same with snake_case.
Type files: sdk/js/restact.d.ts, sdk/python/restact.pyi, sdk/python/__builtins__.pyi.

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
JS_RECEIVERS = {"g": "", "obj": "obj", "caller": "caller", "llm_obj": "llm", "console": "console",
                "request_obj": "request", "response_obj": "response"}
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

def wit_functions(root):
    texts = []
    wd = os.path.join(root, "wit")
    for n in sorted(os.listdir(wd)):
        if n.endswith(".wit"):
            texts.append(strip_c_comments(read(os.path.join(wd, n))))
    imported = set()
    for t in texts:
        imported |= set(re.findall(r"\bimport\s+([\w-]+)\s*;", t))
    funcs = set()
    for t in texts:
        for m in re.finditer(r"\binterface\s+([\w-]+)\s*\{", t):
            if m.group(1) not in imported:
                continue
            end = match_brace(t, m.end() - 1)
            for f in re.findall(r"^\s*([\w-]+)\s*:\s*func\s*\(", t[m.end():end], flags=re.M):
                funcs.add(f"{m.group(1)}.{f}")
    return funcs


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

def js_installed(src):
    """Return (installed, namespaces, problems) for install_globals, or None if it is absent.

    Only `<recv>.set("literal", ..)` on the known receivers, and `g.set("ns", recv)` publishing a
    namespace, are understood. Any other use of those variables inside install_globals (a `.prop(`
    definition, a computed member name, a helper that receives the object) is reported as a problem
    rather than silently missed."""
    m = re.search(r"\bfn\s+install_globals\b", src)
    if not m:
        return None
    end = re.search(r"^\}", src[m.end():], flags=re.M)
    body = strip_c_comments(src[m.end():m.end() + end.start()] if end else src[m.end():])
    out, spaces, problems = set(), {}, []
    recvs = "|".join(JS_RECEIVERS)
    for name, var in re.findall(r"\bg\.set\(\s*\"(\w+)\"\s*,\s*(\w+)\s*\)", body):
        if name in NAMESPACES:
            if JS_RECEIVERS.get(var) == name:
                spaces[name] = var
            else:
                problems.append(f"install_globals publishes {name} from {var}, not its own object")
    for recv, name in re.findall(r"\b(%s)\.set\(\s*\"(\w+)\"" % recvs, body):
        pre = JS_RECEIVERS[recv]
        if pre == "" and name in NAMESPACES:
            continue
        out.add(f"{pre}.{name}" if pre else name)
    # whatever is left of the receivers' uses after the understood forms are removed is unreadable
    rest = body
    rest = re.sub(r"\bg\.set\(\s*\"\w+\"\s*,\s*\w+\s*\)", "", rest)
    rest = re.sub(r"\b(%s)\.set\(\s*\"\w+\"" % recvs, "", rest)
    rest = re.sub(r"\blet\s+(?:mut\s+)?(%s)\b" % recvs, "", rest)
    rest = re.sub(r"\"(?:[^\"\\\n]|\\.)*\"", '""', rest)
    for u in sorted(set(re.findall(r"\b(%s)\b\s*(\.\s*\w+|[,)\n;(]|$)" % recvs, rest))):
        problems.append(f"install_globals uses `{u[0]}{u[1].strip()}` in a form the gate cannot read "
                        "(only `<obj>.set(\"literal\", ..)` registrations are understood)")
    return out, spaces, problems


def py_arms(src):
    """(fn_arms, method_arms, plain_arms, problems) from the `dispatch` match, like the runner's own pin."""
    d = re.search(r"\bfn\s+dispatch\s*\(", src)
    if not d:
        return None
    body = src[d.end():]
    end = re.search(r"^\}", body, flags=re.M)
    body = body[:end.start()] if end else body
    fn_arms, method_arms, plain, problems = set(), set(), set(), []
    for line in body.splitlines():
        l = line.strip()
        if not (l.startswith('"') or l.startswith("|")):
            continue
        if "=>" not in l:
            problems.append(f"dispatch arm pattern is split across lines, keep it on one line: {l}")
            continue
        pat = l.split("=>", 1)[0]
        names = set(re.findall(r"\"(\w+)\"", pat))
        if re.search(r"\bif\s+method_call\b", pat):
            method_arms |= names
        elif re.search(r"\bif\s+!\s*method_call\b", pat):
            fn_arms |= names
        else:
            plain |= names
    return fn_arms, method_arms, plain, problems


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


# ---- the gate --------------------------------------------------------------------------------

def run(root):
    fails = []
    fail = fails.append
    try:
        table = json.loads(read(os.path.join(root, "sdk", "bindings.json")))
        if table.get("version") != 1 or isinstance(table.get("version"), bool):
            raise ValueError(f"sdk/bindings.json version is {table.get('version')!r}, this gate reads version 1")
        funcs = table["functions"]
        extras = table.get("extras", {})
        wit = wit_functions(root)
    except (OSError, ValueError, KeyError, AttributeError) as e:
        print(f"check-verb-types: cannot run: {e}", file=sys.stderr)
        return 2

    # 1 + 4: table against WIT, exemptions
    for f in sorted(wit - set(funcs)):
        fail(f"wit function {f} has no row in sdk/bindings.json")
    for f in sorted(set(funcs) - wit):
        fail(f"sdk/bindings.json row {f} names no guest-imported wit function")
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
            print("check-verb-types: cannot run: examples/js-runner/src/lib.rs: install_globals not found", file=sys.stderr)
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
                fail(f"js-runner never publishes the {ns} global (no g.set(\"{ns}\", ..))")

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
        got = py_declared(pyi)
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
        ext, (fn_arms, method_arms, plain, arm_probs), spaces = r
        for pr in arm_probs:
            fail(f"py-runner: {pr}")
        funcs_py = {n for n in want["py"] if "." not in n}
        meth_py = {n.split(".")[1] for n in want["py"] if "." in n}
        spaces_py = {n.split(".")[0] for n in want["py"] if "." in n}
        for n in sorted(funcs_py - ext):
            fail(f"py-runner EXTERNALS lacks {n}")
        for n in sorted(ext - funcs_py):
            fail(f"py-runner EXTERNALS has {n}, which sdk/bindings.json does not list")
        for n in sorted(meth_py - method_arms - plain):
            fail(f"py-runner dispatch has no method arm for {n}")
        for n in sorted((method_arms | plain) - meth_py - funcs_py):
            fail(f"py-runner dispatch has an arm {n}, which sdk/bindings.json does not list")
        for n in sorted(fn_arms - funcs_py):
            fail(f"py-runner dispatch has a function arm {n}, which sdk/bindings.json does not list")
        for n in sorted(funcs_py - fn_arms - plain):
            fail(f"py-runner dispatch has no function arm for {n}")
        for n in sorted(spaces_py - spaces):
            fail(f"py-runner does not bind the {n} global")
        for n in sorted(spaces - spaces_py):
            fail(f"py-runner binds the {n} global, which sdk/bindings.json does not list")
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
