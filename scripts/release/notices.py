#!/usr/bin/env python3
"""Third-party licence notices: generator and gates (see scripts/release/notices.sh for the modes).

Every shipped artifact has one committed file under release/notices/. The files carry no crate versions, so a
version-only dependency bump regenerates them byte for byte; fingerprint.txt records what the notices depend on
(licence expression and licence-file hashes per crate) so a bump that changes a licence still fails the pull
request. Stdlib only, run with `python3 -I`.
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

try:
    import tomllib
except ImportError:  # Python < 3.11
    import tomli as tomllib

ABOUT_VERSION = "0.9.3"
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"]
FULL_FEATURES = "openbao otel postgres"
HEADER = "scripts/release/notices.sh (cargo-about %s)" % ABOUT_VERSION
RULE = "-" * 80
ELECTION_PRODUCTS = ("restactd", "restactd-full", "restact", "restact-conformance")
LICENSEISH = ("license", "licence", "copying", "notice", "unlicense", "copyright")
JS_TARGET = "wasm32-wasip2"


class Refusal(Exception):
    pass


ERRS = []


def err(msg):
    if msg not in ERRS:
        ERRS.append(msg)


def die(msg):
    raise Refusal(msg)


# ---- the product table (the one copy; --check compares it with the release scripts) -----------------------------------

class Graph:
    def __init__(self, gid, manifest, target, features=None, nodefault=False, per_target=False):
        self.gid, self.manifest, self.target = gid, manifest, target
        self.features, self.nodefault, self.per_target = features, nodefault, per_target


def build_graphs():
    g = {}
    for t in TARGETS:
        g["host@" + t] = Graph("host@" + t, "host/Cargo.toml", t, per_target=True)
        g["host-full@" + t] = Graph("host-full@" + t, "host/Cargo.toml", t, features=FULL_FEATURES, per_target=True)
        g["cli@" + t] = Graph("cli@" + t, "cli/Cargo.toml", t, per_target=True)
        g["conformance@" + t] = Graph("conformance@" + t, "conformance/Cargo.toml", t, per_target=True)
    for n in ("js-runner", "py-runner", "wasm-runner"):
        g[n] = Graph(n, "examples/%s/Cargo.toml" % n, "wasm32-wasip2")
    g["wasm-runner-nodefault"] = Graph("wasm-runner-nodefault", "examples/wasm-runner/Cargo.toml", "wasm32-wasip2", nodefault=True)
    for n, t in (("demo", "wasm32-wasip1"), ("word-count", "wasm32-wasip1"), ("http-probe", "wasm32-wasip1"), ("netizen", "wasm32-wasip2")):
        g[n] = Graph(n, "examples/%s/Cargo.toml" % n, t)
    return g


GRAPHS = build_graphs()
RUNNER_GRAPHS = ["js-runner", "py-runner"]
FIXTURE_GRAPHS = ["demo", "word-count", "http-probe", "netizen"]


class Art:
    def __init__(self, product, target, graphs, runners):
        self.product, self.target, self.graphs, self.runners = product, target, graphs, runners
        self.file = ("%s-%s.txt" % (product, target)) if target else product + ".txt"
        self.label = ("%s (%s)" % (product, target)) if target else product


def build_arts():
    arts = []
    for t in TARGETS:
        arts.append(Art("restactd", t, ["host@" + t] + RUNNER_GRAPHS, True))
        arts.append(Art("restactd-full", t, ["host-full@" + t] + RUNNER_GRAPHS, True))
        arts.append(Art("restact", t, ["cli@" + t], False))
        arts.append(Art("restact-conformance", t, ["conformance@" + t] + FIXTURE_GRAPHS, False))
    arts.append(Art("restactd-runners", None, RUNNER_GRAPHS + ["wasm-runner", "wasm-runner-nodefault"], True))
    return arts


ARTS = build_arts()
OUTPUT_FILES = sorted([a.file for a in ARTS] + ["fingerprint.txt"])


def graphs_for_target(target):
    return [g for g in GRAPHS.values() if (not g.per_target) or g.target == target]


# ---- small helpers -----------------------------------------------------------------------------------------------------

def sha256_bytes(b):
    return hashlib.sha256(b).hexdigest()


def read_bytes(p):
    with open(p, "rb") as f:
        return f.read()


def read_text(p):
    return read_bytes(p).decode("utf-8", "replace")


def norm_key(text):
    return re.sub(r"\s+", " ", text).strip()


def clean(text):
    return text.replace("\r\n", "\n").replace("\r", "\n").strip("\n") + "\n"


def load_toml(p):
    try:
        return tomllib.loads(read_text(p))
    except (OSError, ValueError) as e:
        die("cannot read %s: %s" % (p, e))


class Ctx:
    def __init__(self, root):
        self.root = root
        self.ndir = os.path.join(root, "release", "notices")

    def p(self, *a):
        return os.path.join(self.root, *a)

    def n(self, *a):
        return os.path.join(self.ndir, *a)


# ---- configuration: deny.toml, the base config, texts.toml -------------------------------------------------------------

def load_deny(ctx):
    d = load_toml(ctx.p("deny.toml"))
    lic = d.get("licenses", {})
    allow = lic.get("allow", [])
    if not allow:
        die("deny.toml has no [licenses] allow list")
    return {"allow": list(allow), "threshold": lic.get("confidence-threshold", 0.8), "exceptions": list(lic.get("exceptions", []))}


GEN_ONLY = ("prefer", "fallback-ok", "threshold", "notice", "fallback")


def has_key(o, key):
    if isinstance(o, dict):
        return key in o or any(has_key(v, key) for v in o.values())
    if isinstance(o, list):
        return any(has_key(v, key) for v in o)
    return False


def load_base(ctx, deny):
    p = ctx.n("about.base.toml")
    if not os.path.exists(p):
        die("release/notices/about.base.toml is missing")
    b = load_toml(p)
    if has_key(b, "accepted"):
        die("about.base.toml sets accepted: the accepted list is deny.toml's [licenses] allow and its exceptions, never the base's")
    prefer = b.get("prefer", [])
    for lic in prefer:
        if lic not in deny["allow"]:
            die("about.base.toml prefer entry %s is not in deny.toml's [licenses] allow" % lic)
    if "threshold" in b and float(b["threshold"]) != float(deny["threshold"]):
        die("about.base.toml threshold %s differs from deny.toml's confidence-threshold %s" % (b["threshold"], deny["threshold"]))
    for n in b.get("notice", []):
        for k in ("crate", "path", "evidence"):
            if not n.get(k):
                die("about.base.toml [[notice]] %r lacks %s (a reviewed NOTICE needs its evidence)" % (n.get("crate", "?"), k))
        if "carry" not in n:
            die("about.base.toml [[notice]] for %s lacks carry" % n["crate"])
    for f in b.get("fallback", []):
        for k in ("crate", "license", "evidence"):
            if not f.get(k):
                die("about.base.toml [[fallback]] %r lacks %s" % (f.get("crate", "?"), k))
    return b


def load_texts(ctx):
    p = ctx.n("texts.toml")
    if not os.path.exists(p):
        die("release/notices/texts.toml is missing")
    t = load_toml(p)
    for e in t.get("text", []):
        for k in ("crate", "version", "sha256"):
            if not e.get(k):
                die("texts.toml [[text]] %r lacks %s" % (e.get("crate", "?"), k))
        if bool(e.get("alias")) == bool(e.get("file")):
            die("texts.toml [[text]] for %s needs exactly one of alias or file" % e["crate"])
        if e.get("file"):
            for k in ("repo", "commit", "path"):
                if not e.get(k):
                    die("texts.toml [[text]] for %s records no %s of the vendored file" % (e["crate"], k))
    return t


def toml_key(k):
    return k if re.match(r"^[A-Za-z0-9_-]+$", k) else json.dumps(k)


def toml_val(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return repr(v)
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, list):
        return "[" + ", ".join(toml_val(x) for x in v) + "]"
    die("cannot write TOML value %r" % (v,))


def toml_dump(d, prefix=""):
    out = []
    scalars = [(k, v) for k, v in d.items() if not isinstance(v, dict) and not (isinstance(v, list) and v and isinstance(v[0], dict))]
    for k, v in scalars:
        out.append("%s = %s" % (toml_key(k), toml_val(v)))
    for k, v in d.items():
        name = (prefix + "." if prefix else "") + toml_key(k)
        if isinstance(v, dict):
            out.append("")
            out.append("[%s]" % name)
            out.append(toml_dump(v, name).rstrip("\n"))
        elif isinstance(v, list) and v and isinstance(v[0], dict):
            for item in v:
                out.append("")
                out.append("[[%s]]" % name)
                out.append(toml_dump(item, name).rstrip("\n"))
    return "\n".join(out) + "\n"


def make_about_config(base, deny):
    prefer = base.get("prefer", [])
    cfg = {"accepted": prefer + [x for x in deny["allow"] if x not in prefer]}
    for k, v in base.items():
        if k not in GEN_ONLY:
            cfg[k] = v
    for ex in deny["exceptions"]:
        name = ex.get("name")
        if not name:
            continue
        cfg.setdefault(name, {})["accepted"] = list(ex.get("allow", []))
    return cfg


# ---- running the tools -------------------------------------------------------------------------------------------------

def run(cmd, cwd=None, capture=True):
    try:
        r = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE if capture else None, stderr=subprocess.PIPE)
    except OSError as e:
        die("cannot run %s: %s" % (cmd[0], e))
    if r.returncode != 0:
        tail = r.stderr.decode("utf-8", "replace").strip().splitlines()[-6:]
        die("%s failed (exit %d): %s" % (" ".join(cmd[:3]), r.returncode, " | ".join(tail)))
    return r.stdout


def require_about():
    out = run(["cargo-about", "--version"]).decode().split()
    if not out or out[-1] != ABOUT_VERSION:
        die("cargo-about %s is required, found %s" % (ABOUT_VERSION, out[-1] if out else "none"))


def feature_args(g):
    if g.features:
        return ["--features", g.features]
    if g.nodefault:
        return ["--no-default-features"]
    return []


def cargo_fetch(ctx, manifests, done):
    for m in manifests:
        if m not in done:
            run(["cargo", "fetch", "--locked", "--manifest-path", ctx.p(m)], cwd=ctx.root)
            done.add(m)


def cargo_metadata(ctx, g):
    out = run(["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", g.target,
               "--manifest-path", ctx.p(g.manifest)] + feature_args(g), cwd=ctx.root)
    return json.loads(out)


def cargo_about(ctx, g, cfgpath, threshold, tmp):
    out = os.path.join(tmp, "about-%s.json" % re.sub(r"[^A-Za-z0-9_.-]", "_", g.gid))
    run(["cargo-about", "generate", "--frozen", "--format", "json", "-c", cfgpath, "-m", ctx.p(g.manifest)]
        + feature_args(g) + ["--target", g.target, "--threshold", str(threshold), "-o", out], cwd=ctx.root)
    return json.loads(read_text(out))


def tree_packages(ctx, g):
    """(name, version) of every crate cargo tree prints for the graph over normal and build edges."""
    tree = run(["cargo", "tree", "--manifest-path", ctx.p(g.manifest), "-e", "normal,build", "--locked", "--target", g.target,
                "--prefix", "none", "--format", "{p}"] + feature_args(g), cwd=ctx.root).decode()
    return {m.groups() for m in (re.match(r"^(\S+) v(\S+)", ln) for ln in tree.splitlines()) if m}


def graph_packages(meta):
    """The packages reachable from the graph's root over normal and build edges, and the workspace member ids."""
    pk = {p["id"]: p for p in meta["packages"]}
    members = set(meta.get("workspace_members", []))
    res = meta.get("resolve") or {}
    nodes = {n["id"]: n for n in res.get("nodes", [])}
    start = [res["root"]] if res.get("root") else sorted(members)
    seen = set()
    todo = list(start)
    while todo:
        i = todo.pop()
        if i in seen or i not in pk:
            continue
        seen.add(i)
        for d in (nodes.get(i) or {}).get("deps", []):
            kinds = d.get("dep_kinds") or [{"kind": None}]
            if any(k.get("kind") != "dev" for k in kinds):
                todo.append(d["pkg"])
    return [pk[i] for i in sorted(seen) if i not in members], members


# ---- crate directories: licence-ish files, NOTICE scan ----------------------------------------------------------------

def crate_dir(pkg):
    return os.path.dirname(pkg["manifest_path"])


def licenseish_hashes(d, extra):
    shas = set()

    def add(path):
        try:
            shas.add(sha256_bytes(norm_key(read_text(path)).encode()))
        except OSError:
            pass

    try:
        names = sorted(os.listdir(d))
    except OSError:
        names = []
    for n in names:
        if n.lower().startswith(LICENSEISH):
            p = os.path.join(d, n)
            if os.path.isdir(p):
                for r, ds, fs in os.walk(p):
                    ds.sort()
                    for f in sorted(fs):
                        add(os.path.join(r, f))
            elif os.path.isfile(p):
                add(p)
    for rel in extra:
        p = os.path.join(d, rel)
        if os.path.isfile(p):
            add(p)
    return sorted(shas)


def find_notices(d):
    """NOTICE files in the crate root and its first two directory levels, as relative paths."""
    found = []
    base_depth = d.rstrip(os.sep).count(os.sep)
    for r, ds, fs in os.walk(d):
        ds[:] = sorted(x for x in ds if x not in (".git", "target"))
        if r.rstrip(os.sep).count(os.sep) - base_depth >= 2:
            ds[:] = []
        for f in fs:
            if f.lower().startswith("notice"):
                found.append(os.path.relpath(os.path.join(r, f), d).replace(os.sep, "/"))
    return sorted(found)


def reviewed_notices(base):
    out = {}
    for n in base.get("notice", []):
        out.setdefault(n["crate"], {})[n["path"]] = n
    return out


def clarify_paths(base, name):
    c = base.get(name)
    if not isinstance(c, dict):
        return []
    return [f["path"] for f in c.get("clarify", {}).get("files", []) if f.get("path")]


def check_notices(pkgs, base, gid):
    rev = reviewed_notices(base)
    for p in pkgs:
        for rel in find_notices(crate_dir(p)):
            if rel not in rev.get(p["name"], {}):
                err("unreviewed NOTICE file %s in crate %s (graph %s): review it and list it as a [[notice]] with its evidence in "
                    "release/notices/about.base.toml" % (rel, p["name"], gid))


# ---- fingerprint -------------------------------------------------------------------------------------------------------

def declared_license(p):
    return p.get("license") or ("(see " + p["license_file"] + ")" if p.get("license_file") else "(none declared)")


def graph_fingerprint(pkgs, base):
    rev = reviewed_notices(base)
    lines = set()
    for p in pkgs:
        extra = clarify_paths(base, p["name"]) + sorted(rev.get(p["name"], {}))
        shas = licenseish_hashes(crate_dir(p), extra)
        lines.add((p["name"], declared_license(p), ",".join(shas) if shas else "-"))
    return lines


def fingerprint_text(per_graph):
    out = ["# Licence fingerprint: per graph and crate, the declared licence expression and the sha256 of each licence-ish",
           "# file (whitespace-normalised). Generated by scripts/release/notices.sh --generate; do not edit."]
    rows = []
    for gid, lines in per_graph.items():
        for name, lic, shas in lines:
            rows.append("%s\t%s\t%s\t%s" % (gid, name, lic, shas))
    return "\n".join(out + sorted(rows)) + "\n"


def parse_fingerprint(text):
    d = {}
    for ln in text.splitlines():
        if not ln or ln.startswith("#"):
            continue
        parts = ln.split("\t")
        if len(parts) != 4:
            die("fingerprint.txt has a malformed line: %r" % ln)
        d.setdefault(parts[0], set()).add((parts[1], parts[2], parts[3]))
    return d


def diff_fingerprint(want, got, gid):
    """Messages for one graph: crates added, removed or changed."""
    msgs = []
    wn = {}
    gn = {}
    for n, l, s in want:
        wn.setdefault(n, set()).add((l, s))
    for n, l, s in got:
        gn.setdefault(n, set()).add((l, s))
    for n in sorted(set(wn) | set(gn)):
        if n not in wn:
            msgs.append("crate %s was added to graph %s" % (n, gid))
        elif n not in gn:
            msgs.append("crate %s was removed from graph %s" % (n, gid))
        elif wn[n] != gn[n]:
            what = "licence expression" if {l for l, _ in wn[n]} != {l for l, _ in gn[n]} else "licence file text"
            msgs.append("crate %s changed its %s in graph %s" % (n, what, gid))
    return msgs


# ---- generate ----------------------------------------------------------------------------------------------------------

class GraphData:
    def __init__(self, g, meta, about):
        self.g, self.about = g, about
        self.pkgs, self.members = graph_packages(meta)


def index_about(about):
    """crate id -> [(licence id, source path, text)] from cargo-about's licence entries."""
    idx = {}
    for lic in about.get("licenses", []):
        for u in lic.get("used_by", []):
            idx.setdefault(u["crate"]["id"], []).append((lic.get("id"), lic.get("source_path"), lic.get("text", "")))
    return idx


def resolve_crate_texts(p, gd, aidx, texts_by_name, base, ctx):
    """The texts one crate ships with: [(licence id or None, text)]. Records gate failures."""
    name, ver = p["name"], p["version"]
    ent = texts_by_name.get(name)
    if ent is not None:
        if ent["version"] != ver:
            err("texts.toml covers %s %s but the graph has %s: renew the entry (fetch the new licence file)" % (name, ent["version"], ver))
            return []
        if ent.get("file"):
            return [(None, read_text(ctx.n(ent["file"])))]
        src_name, _, src_ver = ent["alias"].partition("@")
        src = [x for x in gd.about["crates"] if x["package"]["name"] == src_name]
        if not src:
            err("texts.toml aliases %s to %s, which is not in graph %s" % (name, ent["alias"], gd.g.gid))
            return []
        if any(x["package"]["version"] != src_ver for x in src):
            err("texts.toml aliases %s to %s but the graph has %s %s: renew the entry" % (name, ent["alias"], src_name, src[0]["package"]["version"]))
            return []
        got = []
        for x in aidx.get(src[0]["package"]["id"], []):
            if all(x[2] != y[2] for y in got):
                got.append(x)
        if len(got) != 1:
            err("texts.toml aliases %s to %s, which has %d licence texts, want one" % (name, ent["alias"], len(got)))
            return []
        if sha256_bytes(got[0][2].encode()) != ent["sha256"]:
            err("alias %s -> %s: the source text changed (sha256 %s, texts.toml records %s); review it and renew the entry"
                % (name, ent["alias"], sha256_bytes(got[0][2].encode()), ent["sha256"]))
            return []
        return [(None, got[0][2])]
    out = []
    fb_ok = set(base.get("fallback-ok", []))
    fb_crate = {(f["crate"], f["license"]) for f in base.get("fallback", [])}
    got = aidx.get(p["id"], [])
    if not got:
        err("crate %s has no licence text in the cargo-about output" % name)
    for lid, sp, text in got:
        if sp is None and lid not in fb_ok and (name, lid) not in fb_crate:
            err("crate %s (declared %s) ships no licence file cargo-about could match, so it would carry the canonical %s text: add its "
                "upstream licence to texts.toml, a clarify in about.base.toml, or the licence to fallback-ok" % (name, declared_license(p), lid))
        out.append((lid, text))
    return out


def carried_notices(p, base):
    out = []
    for path, n in sorted(reviewed_notices(base).get(p["name"], {}).items()):
        if n.get("carry"):
            f = os.path.join(crate_dir(p), path)
            if not os.path.isfile(f):
                err("reviewed NOTICE %s of crate %s is not in the crate" % (path, p["name"]))
            else:
                out.append((None, read_text(f)))
    return out


def render(art, gdatas, texts, base, ctx, tcache, llvm_text):
    crates = {}
    for gid in art.graphs:
        for p in gdatas[gid].pkgs:
            crates[p["id"]] = p
    plist = sorted(crates.values(), key=lambda p: (p["name"], p["version"]))
    index = sorted({"%s %s" % (p["name"], declared_license(p)) for p in plist})
    blocks = {}
    for p in plist:
        items = list(tcache[p["id"]])
        if "LLVM-exception" in (p.get("license") or ""):
            done = False
            for i, (lid, t) in enumerate(items):
                if lid == "Apache-2.0":
                    items[i] = (lid, t.rstrip("\n") + "\n\n" + llvm_text.strip("\n") + "\n")
                    done = True
            if not done:
                items.append((None, llvm_text))
        items += carried_notices(p, base)
        for _, t in items:
            k = norm_key(t)
            b = blocks.setdefault(k, {"text": clean(t), "crates": set()})
            b["crates"].add(p["name"])
    names = {p["name"] for p in plist}
    elections = []
    for e in texts.get("text", []):
        if e.get("elected") and e["crate"] in names:
            decl = [p for p in plist if p["name"] == e["crate"]][0]
            elections.append("%s: %s (declared %s)" % (e["crate"], e["elected"], declared_license(decl)))
    out = ["THIRD-PARTY LICENSES", "Artifact: " + art.label, "Generator: " + HEADER,
           "Third-party components only; the project's own licence is in LICENSE.", "", "INDEX"]
    out += index + [""]
    if elections:
        out += ["LICENSE ELECTIONS"] + sorted(set(elections)) + [""]
    out += ["LICENSE TEXTS", ""]
    for k, b in sorted(blocks.items(), key=lambda kv: (min(kv[1]["crates"]), kv[0])):
        out += [RULE, "Used by:"] + ["  " + n for n in sorted(b["crates"])] + [RULE, b["text"].rstrip("\n"), ""]
    tc = texts.get("toolchain", {})
    comps = [c for c in tc.get("component", []) if art.runners or not c.get("runners")]
    ver = {"rust": tc.get("rust", ""), "wasi-sdk": tc.get("wasi-sdk", "")}
    out += ["TOOLCHAIN COMPONENTS", ""]
    for c in comps:
        out.append("%s %s: %s" % (c["name"], ver[c["tie"]], c["license"]))
    for c in comps:
        out += ["", RULE, "%s %s" % (c["name"], ver[c["tie"]]), RULE, clean(read_text(ctx.n(c["file"]))).rstrip("\n")]
    return "\n".join(out) + "\n"


def verify_text_files(ctx, texts):
    for e in texts.get("text", []):
        if e.get("file"):
            p = ctx.n(e["file"])
            if not os.path.isfile(p):
                err("texts.toml: %s for %s is missing" % (e["file"], e["crate"]))
            elif sha256_bytes(read_bytes(p)) != e["sha256"]:
                err("texts.toml: sha256 of %s (crate %s) is %s, not the recorded %s" % (e["file"], e["crate"], sha256_bytes(read_bytes(p)), e["sha256"]))
    for c in texts.get("toolchain", {}).get("component", []):
        p = ctx.n(c["file"])
        if not os.path.isfile(p):
            err("texts.toml: toolchain text %s is missing" % c["file"])
        elif sha256_bytes(read_bytes(p)) != c["sha256"]:
            err("texts.toml: sha256 of toolchain text %s is %s, not the recorded %s" % (c["file"], sha256_bytes(read_bytes(p)), c["sha256"]))


def lock_inputs(ctx, deny):
    ins = {}
    for rel in ("about.base.toml", "texts.toml"):
        ins["release/notices/" + rel] = sha256_bytes(read_bytes(ctx.n(rel)))
    td = ctx.n("texts")
    if os.path.isdir(td):
        for f in sorted(os.listdir(td)):
            ins["release/notices/texts/" + f] = sha256_bytes(read_bytes(os.path.join(td, f)))
    for rel in ("scripts/release/notices.sh", "scripts/release/notices.py"):
        ins[rel] = sha256_bytes(read_bytes(ctx.p(rel)))
    ins["deny.toml [licenses]"] = sha256_bytes(json.dumps(
        {"allow": deny["allow"], "threshold": deny["threshold"], "exceptions": deny["exceptions"]}, sort_keys=True).encode())
    return ins


def lock_text(inputs, outputs):
    rows = dict(inputs)
    for f, c in outputs.items():
        rows["release/notices/" + f] = sha256_bytes(c.encode())
    out = ["# Inputs and outputs of the third-party notices generator (scripts/release/notices.sh).",
           "# Regenerate with `make notices`; never edit by hand.", ""]
    for k in sorted(rows):
        out += ["# " + k, rows[k], ""]
    return "\n".join(out)


def parse_lock(text):
    d, cur = {}, None
    for ln in text.splitlines():
        if ln.startswith("# ") and not ln.startswith("# Inputs") and not ln.startswith("# Regenerate"):
            cur = ln[2:]
        elif ln and not ln.startswith("#") and cur:
            d[cur] = ln.strip()
            cur = None
    return d


def lock_texts_by_name(texts):
    d = {}
    for e in texts.get("text", []):
        d[e["crate"]] = e
    return d


def generate(ctx, outdir):
    deny = load_deny(ctx)
    base = load_base(ctx, deny)
    texts = load_texts(ctx)
    verify_text_files(ctx, texts)
    llvm_text = read_text(ctx.n("texts", "llvm-exception.txt"))
    require_about()
    tmp = tempfile.mkdtemp(prefix="notices.", dir=os.environ.get("TMPDIR") or "/tmp")
    try:
        cfgp = os.path.join(tmp, "about.toml")
        with open(cfgp, "w") as f:
            f.write(toml_dump(make_about_config(base, deny)))
        fetched = set()
        gdatas = {}
        tbn = lock_texts_by_name(texts)
        tcache = {}
        fp = {}
        for gid, g in GRAPHS.items():
            cargo_fetch(ctx, [g.manifest], fetched)
            meta = cargo_metadata(ctx, g)
            about = cargo_about(ctx, g, cfgp, deny["threshold"], tmp)
            gd = GraphData(g, meta, about)
            member_ids = gd.members
            about_pkgs = {c["package"]["id"]: c["package"] for c in about.get("crates", []) if c["package"]["id"] not in member_ids}
            # cargo metadata unifies features across every target and workspace member, so its graph holds crates this
            # build never compiles; cargo tree is the exact set, and cargo-about must cover all of it.
            built = tree_packages(ctx, g)
            for p in gd.pkgs:
                if p["id"] not in about_pkgs and (p["name"], p["version"]) in built:
                    err("graph %s: crate %s is in the cargo dependency graph but not in the cargo-about output" % (gid, p["name"]))
            gd.pkgs = [about_pkgs[i] for i in sorted(about_pkgs)]
            gdatas[gid] = gd
            check_notices(gd.pkgs, base, gid)
            aidx = index_about(about)
            for p in gd.pkgs:
                if p["id"] not in tcache:
                    tcache[p["id"]] = resolve_crate_texts(p, gd, aidx, tbn, base, ctx)
            fp[gid] = graph_fingerprint(graph_packages(meta)[0], base)
        if ERRS:
            return None
        outputs = {}
        for a in ARTS:
            outputs[a.file] = render(a, gdatas, texts, base, ctx, tcache, llvm_text)
        outputs["fingerprint.txt"] = fingerprint_text(fp)
        if ERRS:
            return None
        outputs["notices.lock"] = lock_text(lock_inputs(ctx, deny), {k: v for k, v in outputs.items()})
        os.makedirs(outdir, exist_ok=True)
        for f, c in outputs.items():
            p = os.path.join(outdir, f)
            with open(p, "w", newline="\n") as fh:
                fh.write(c)
            os.chmod(p, 0o644)
        return outputs
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


# ---- check (offline) ---------------------------------------------------------------------------------------------------

def parse_lockfile_versions(ctx):
    vers = {}
    paths = [ctx.p("Cargo.lock")]
    ex = ctx.p("examples")
    if os.path.isdir(ex):
        for d in sorted(os.listdir(ex)):
            q = os.path.join(ex, d, "Cargo.lock")
            if os.path.isfile(q):
                paths.append(q)
    for q in paths:
        if not os.path.isfile(q):
            continue
        for pk in load_toml(q).get("package", []):
            vers.setdefault(pk["name"], set()).add(pk["version"])
    return vers


def read_env_file(p):
    d = {}
    if os.path.isfile(p):
        for ln in read_text(p).splitlines():
            m = re.match(r"^([A-Z0-9_]+)=(.*)$", ln.strip())
            if m:
                d[m.group(1)] = m.group(2).strip().strip('"')
    return d


def check_drift(ctx):
    sums = read_text(ctx.p("scripts/release/checksums.sh"))
    m = re.search(r'^TARGETS="([^"]*)"', sums, re.M)
    if not m or sorted(m.group(1).split()) != sorted(TARGETS):
        err("product table drift: checksums.sh TARGETS is %r, notices.py has %r" % (m.group(1) if m else None, " ".join(TARGETS)))
    bb = read_text(ctx.p("scripts/release/build-binaries.sh"))
    feats = re.findall(r"--features\s+([^\s;]+)", bb)
    if FULL_FEATURES.replace(" ", ",") not in feats:
        err("product table drift: build-binaries.sh --features is %r, notices.py builds restactd-full with %s" % (feats, FULL_FEATURES.replace(" ", ",")))
    pk = read_text(ctx.p("scripts/release/package.sh"))
    m = re.search(r"BIN\s*=\s*\{(.*?)\}", pk, re.S)
    prods = sorted(re.findall(r'"([^"]+)"\s*:', m.group(1))) if m else []
    want = sorted(ELECTION_PRODUCTS)
    if prods != want:
        err("product table drift: package.sh products are %s, notices.py has %s" % (" ".join(prods), " ".join(want)))


def check_js_target(ctx):
    for rel in ("scripts/build-js-runner.sh", "scripts/release/runners-inner.sh"):
        p = ctx.p(rel)
        if not os.path.isfile(p):
            err("%s is missing: the NOTICE review of rquickjs-sys needs the js-runner build target" % rel)
            continue
        seen = False
        for ln in read_text(p).splitlines():
            if ln.lstrip().startswith("#"):
                continue
            if rel.endswith("runners-inner.sh") and "examples/js-runner" not in ln:
                continue
            for tv in re.findall(r"--target[ =]+([A-Za-z0-9_.-]+)", ln):
                seen = True
                if tv != JS_TARGET:
                    err("%s builds the js-runner for %s, not %s: the reviewed rquickjs-sys vendor/wasi-libc NOTICE assumes the pinned WASI "
                        "SDK's wasi-libc, so re-review it (about.base.toml) before changing the target" % (rel, tv, JS_TARGET))
        if not seen:
            err("%s names no --target for the js-runner build: the rquickjs-sys NOTICE review assumes %s" % (rel, JS_TARGET))


def check_ties(ctx, texts):
    vers = parse_lockfile_versions(ctx)
    for e in texts.get("text", []):
        names = [(e["crate"], e["version"])]
        if e.get("alias"):
            a, _, v = e["alias"].partition("@")
            names.append((a, v))
        for n, v in names:
            got = vers.get(n)
            if got and got != {v}:
                err("texts.toml records %s %s but the Cargo.lock files have %s: fetch the new upstream licence and renew the entry"
                    % (n, v, " ".join(sorted(got))))
    tc = texts.get("toolchain", {})
    chan = None
    rt = ctx.p("rust-toolchain.toml")
    if os.path.isfile(rt):
        chan = load_toml(rt).get("toolchain", {}).get("channel")
    if chan != tc.get("rust"):
        err("texts.toml [toolchain] rust is %s but rust-toolchain.toml says %s: renew the Rust standard library text" % (tc.get("rust"), chan))
    sdk = read_env_file(ctx.p("release/versions.env")).get("WASI_SDK_VERSION")
    if sdk != tc.get("wasi-sdk"):
        err("texts.toml [toolchain] wasi-sdk is %s but release/versions.env WASI_SDK_VERSION is %s: renew the wasi-libc and compiler-rt texts"
            % (tc.get("wasi-sdk"), sdk))


def check_mode(ctx):
    deny = load_deny(ctx)
    base = load_base(ctx, deny)
    texts = load_texts(ctx)
    verify_text_files(ctx, texts)
    check_drift(ctx)
    check_js_target(ctx)
    check_ties(ctx, texts)
    allowed = set(OUTPUT_FILES) | {"about.base.toml", "texts.toml", "notices.lock"}
    nd = ctx.ndir
    have = set(os.listdir(nd)) if os.path.isdir(nd) else set()
    for f in sorted(have - allowed - {"texts"}):
        err("release/notices/%s is not a generated notices file: remove it or run make notices" % f)
    for f in OUTPUT_FILES + ["notices.lock"]:
        if f not in have:
            err("release/notices/%s is missing: run make notices" % f)
    if ERRS:
        return
    got = parse_lock(read_text(ctx.n("notices.lock")))
    want = lock_inputs(ctx, deny)
    for f in OUTPUT_FILES:
        want["release/notices/" + f] = sha256_bytes(read_bytes(ctx.n(f)))
    for k in sorted(set(want) | set(got)):
        if want.get(k) != got.get(k):
            err("%s does not match release/notices/notices.lock: run make notices and commit the result" % k)


# ---- fingerprint-check and graph-check ---------------------------------------------------------------------------------

def fingerprint_check(ctx, target):
    deny = load_deny(ctx)
    base = load_base(ctx, deny)
    fpp = ctx.n("fingerprint.txt")
    if not os.path.isfile(fpp):
        die("release/notices/fingerprint.txt is missing: run make notices")
    want = parse_fingerprint(read_text(fpp))
    fetched = set()
    for g in graphs_for_target(target):
        cargo_fetch(ctx, [g.manifest], fetched)
        pkgs, _ = graph_packages(cargo_metadata(ctx, g))
        check_notices(pkgs, base, g.gid)
        got = graph_fingerprint(pkgs, base)
        if g.gid not in want:
            err("fingerprint.txt has no entry for graph %s: run make notices" % g.gid)
            continue
        for m in diff_fingerprint(want[g.gid], got, g.gid):
            err(m + " (run make notices, review the diff and commit it)")


def parse_index(text):
    names = set()
    on = False
    for ln in text.splitlines():
        if ln == "INDEX":
            on = True
        elif on and not ln:
            break
        elif on:
            names.add(ln.split(" ")[0])
    return names


def graph_check(ctx, target):
    fetched = set()
    cache = {}
    members_cache = {}
    for a in ARTS:
        if a.target not in (target, None):
            continue
        p = ctx.n(a.file)
        if not os.path.isfile(p):
            err("release/notices/%s is missing: run make notices" % a.file)
            continue
        idx = parse_index(read_text(p))
        for gid in a.graphs:
            g = GRAPHS[gid]
            if gid not in cache:
                cargo_fetch(ctx, [g.manifest], fetched)
                names = {n for n, _ in tree_packages(ctx, g)}
                if g.manifest not in members_cache:
                    meta = json.loads(run(["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked", "--manifest-path",
                                           ctx.p(g.manifest)], cwd=ctx.root))
                    byid = {x["id"]: x["name"] for x in meta["packages"]}
                    members_cache[g.manifest] = {byid[i] for i in meta.get("workspace_members", []) if i in byid}
                cache[gid] = names - members_cache[g.manifest]
            for n in sorted(cache[gid] - idx):
                err("crate %s is in graph %s but not in release/notices/%s: run make notices" % (n, gid, a.file))


# ---- main --------------------------------------------------------------------------------------------------------------

def usage():
    sys.stderr.write("usage: notices.sh --generate|--check|--verify|--fingerprint-check|--graph-check [--root DIR] [--target T]\n")
    sys.exit(2)


def main(argv):
    mode, root, target = None, None, None
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("--generate", "--check", "--verify", "--fingerprint-check", "--graph-check") and mode is None:
            mode = a
        elif a == "--root" and i + 1 < len(argv):
            root = argv[i + 1]
            i += 1
        elif a == "--target" and i + 1 < len(argv):
            target = argv[i + 1]
            i += 1
        else:
            usage()
        i += 1
    if mode is None:
        usage()
    if root is None:
        root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    ctx = Ctx(os.path.abspath(root))
    if mode in ("--fingerprint-check", "--graph-check") and target not in TARGETS:
        sys.stderr.write("notices: %s needs --target, one of %s\n" % (mode, " ".join(TARGETS)))
        sys.exit(2)
    try:
        if mode == "--generate":
            if generate(ctx, ctx.ndir) is None:
                pass
        elif mode == "--verify":
            tmp = tempfile.mkdtemp(prefix="notices-verify.", dir=os.environ.get("TMPDIR") or "/tmp")
            try:
                outs = generate(ctx, tmp)
                if outs is not None:
                    for f, c in sorted(outs.items()):
                        p = ctx.n(f)
                        if not os.path.isfile(p) or read_bytes(p) != c.encode():
                            err("release/notices/%s differs from a fresh regeneration: run make notices and commit the result" % f)
            finally:
                shutil.rmtree(tmp, ignore_errors=True)
        elif mode == "--check":
            check_mode(ctx)
        elif mode == "--fingerprint-check":
            fingerprint_check(ctx, target)
        elif mode == "--graph-check":
            graph_check(ctx, target)
    except Refusal as e:
        err(str(e))
    if ERRS:
        for m in ERRS:
            sys.stderr.write("notices: %s\n" % m)
        sys.exit(1)


if __name__ == "__main__":
    main(sys.argv[1:])
