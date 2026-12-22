#!/usr/bin/env python3
"""Test helper for notices-test.sh: edits a private copy of the recorded fixtures.

  mut.py FXD REG bump NAME OLD NEW      version-only bump in every graph (licence files copied along)
  mut.py FXD REG add NAME VER EXPR [--fallback] [--notice] [--text T] [--srcpath REL] [--about-only] [--reportas REGREL] [--also-text T]
                                         a crate in the host graph; --srcpath: its only licence text is the file REL inside the
                                         crate (not a root licence file), --about-only: cargo-about reports it, cargo does not,
                                         --reportas: cargo-about reports REGREL (a file in the registry) as the text source,
                                         --also-text: a second MIT item (file LICENSE-MIT) carrying T
  mut.py FXD REG remove NAME            drop a crate from the host graph
  mut.py FXD REG setlic NAME EXPR       change a crate's declared expression in every graph
  mut.py FXD REG retext NAME TEXT       change the licence text cargo-about reports for a crate
"""
import glob, json, os, shutil, sys

fxd, reg, op = sys.argv[1:4]
args = sys.argv[4:]
REGB = "registry+https://github.com/rust-lang/crates.io-index"


def jload(p):
    return json.load(open(p))


def jdump(d, p):
    open(p, "w").write(json.dumps(d, indent=1, sort_keys=True) + "\n")


def walk(o, fn):
    if isinstance(o, dict):
        fn(o)
        for v in o.values():
            walk(v, fn)
    elif isinstance(o, list):
        for v in o:
            walk(v, fn)


def graphs(dirn, pat="*.json"):
    return sorted(glob.glob(os.path.join(fxd, dirn, pat)))


if op == "bump":
    name, old, new = args
    for p in graphs("about") + graphs("metadata"):
        txt = open(p).read()
        txt = txt.replace("#%s@%s" % (name, old), "#%s@%s" % (name, new)).replace("%s-%s/" % (name, old), "%s-%s/" % (name, new))
        d = json.loads(txt)

        def fix(o):
            if o.get("name") == name and o.get("version") == old:
                o["version"] = new
        walk(d, fix)
        jdump(d, p)
    for p in graphs("tree", "*.txt"):
        t = open(p).read().replace("%s v%s" % (name, old), "%s v%s" % (name, new))
        open(p, "w").write(t)
    src, dst = os.path.join(reg, "%s-%s" % (name, old)), os.path.join(reg, "%s-%s" % (name, new))
    if os.path.isdir(src):
        shutil.copytree(src, dst)
elif op == "add":
    name, ver, expr = args[:3]
    fallback = "--fallback" in args
    notice = "--notice" in args
    text = args[args.index("--text") + 1] if "--text" in args else "ADDED-TEXT-FIXTURE\n"
    srcpath = args[args.index("--srcpath") + 1] if "--srcpath" in args else None
    about_only = "--about-only" in args
    reportas = args[args.index("--reportas") + 1] if "--reportas" in args else None
    also = args[args.index("--also-text") + 1] if "--also-text" in args else None
    pkgid = "%s#%s@%s" % (REGB, name, ver)
    mp = "@REG@/%s-%s/Cargo.toml" % (name, ver)
    pk = dict(name=name, version=ver, id=pkgid, source=REGB, license=expr, manifest_path=mp)
    d = reg and os.path.join(reg, "%s-%s" % (name, ver))
    os.makedirs(d, exist_ok=True)
    lic_rel = srcpath or "LICENSE"
    if not fallback:
        lp = os.path.normpath(os.path.join(d, lic_rel))
        os.makedirs(os.path.dirname(lp), exist_ok=True)
        open(lp, "w").write(text)
    if notice:
        open(os.path.join(d, "NOTICE"), "w").write("NOTICE-FIXTURE-TEXT of %s\n" % name)
    for key in ("host",):
        p = os.path.join(fxd, "metadata", key + ".json")
        if not about_only:
            m = jload(p)
            m["packages"].append(pk)
            for n in m["resolve"]["nodes"]:
                if n["id"] in m["workspace_members"]:
                    n["dependencies"].append(pkgid)
                    n["deps"].append(dict(name=name, pkg=pkgid, dep_kinds=[dict(kind=None, target=None)]))
            m["resolve"]["nodes"].append(dict(id=pkgid, dependencies=[], deps=[], features=[]))
            jdump(m, p)
        p = os.path.join(fxd, "about", key + ".json")
        a = jload(p)
        lid = "Apache-2.0" if "Apache" in expr else expr
        a["licenses"].append(dict(name=lid, id=lid, first_of_kind=True, text=("CANONICAL-" + lid + "-FIXTURE\n") if fallback else text,
                                  source_path=None if fallback else "@REG@/" + (reportas or "%s-%s/%s" % (name, ver, lic_rel)), used_by=[dict(crate=pk, path=None)]))
        if also:
            open(os.path.join(d, "LICENSE-MIT"), "w").write(also)
            a["licenses"].append(dict(name="MIT", id="MIT", first_of_kind=True, text=also,
                                      source_path="@REG@/%s-%s/LICENSE-MIT" % (name, ver), used_by=[dict(crate=pk, path=None)]))
        a["crates"].append(dict(package=pk, license=lid))
        jdump(a, p)
        p = os.path.join(fxd, "tree", key + ".txt")
        if not about_only:
            open(p, "a").write("%s v%s\n" % (name, ver))
elif op == "remove":
    (name,) = args
    p = os.path.join(fxd, "metadata", "host.json")
    m = jload(p)
    gone = [x["id"] for x in m["packages"] if x["name"] == name]
    m["packages"] = [x for x in m["packages"] if x["name"] != name]
    m["resolve"]["nodes"] = [n for n in m["resolve"]["nodes"] if n["id"] not in gone]
    for n in m["resolve"]["nodes"]:
        n["dependencies"] = [i for i in n["dependencies"] if i not in gone]
        n["deps"] = [x for x in n["deps"] if x["pkg"] not in gone]
    jdump(m, p)
elif op == "setlic":
    name, expr = args
    for p in graphs("about") + graphs("metadata"):
        d = jload(p)

        def fix(o):
            if o.get("name") == name and "license" in o and "version" in o:
                o["license"] = expr
        walk(d, fix)
        jdump(d, p)
elif op == "retext":
    name, text = args
    for p in graphs("about"):
        d = jload(p)
        for lic in d["licenses"]:
            if any(u["crate"]["name"] == name for u in lic["used_by"]):
                lic["text"] = text
        jdump(d, p)
else:
    sys.exit("mut.py: unknown op " + op)
