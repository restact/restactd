"""The work of sbom.sh: one CycloneDX SBOM per release archive product and per runner component, and one per image.

cargo-cyclonedx reads `cargo metadata`, which unifies features across the workspace, so its list holds crates a build never
compiles. `cargo tree` is the exact set: the list is cut to it, and a built crate missing from the list is refused.
The product table and the cargo helpers are notices.py's, so an SBOM and the licence notices describe the same graphs.
"""
import datetime, importlib.util, io, json, os, re, subprocess, sys, tarfile, urllib.parse, uuid

IMAGE = "ghcr.io/restact/restactd"
CDX_VERSION = "0.5.10"
SPEC_VERSION = "1.5"
RUNNERS = {"js-runner": ["js-runner"], "py-runner": ["py-runner"], "wasm-runner": ["wasm-runner", "wasm-runner-nodefault"]}
VERSION_RE = r"v\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?"
HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("notices", os.path.join(HERE, "notices.py"))
sys.dont_write_bytecode = True
notices = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(notices)


def products():
    """{product: [graph ids]}: the archive products over their targets, then each runner component."""
    table = {}
    for a in notices.ARTS:
        if a.target:
            ids = table.setdefault(a.product, [])
            ids += [g for g in a.graphs if g not in ids]
    table.update(RUNNERS)
    return table


def raw_bom(ctx, g):
    """cargo-cyclonedx's document for one graph. It writes a file beside every workspace member; all are removed."""
    stem = "sbom-%d-%s" % (os.getpid(), re.sub(r"[^A-Za-z0-9]", "-", g.gid))
    try:
        notices.run(["cargo-cyclonedx", "cyclonedx", "-qq", "--manifest-path", ctx.p(g.manifest), "--format", "json", "--spec-version",
                     SPEC_VERSION, "--target", g.target, "--override-filename", stem] + notices.feature_args(g), cwd=ctx.root)
        with open(os.path.join(os.path.dirname(ctx.p(g.manifest)), stem + ".json"), encoding="utf-8") as f:
            return json.load(f)
    finally:
        for d, dirs, files in os.walk(ctx.root):
            dirs[:] = [x for x in dirs if x not in ("target", ".git", "node_modules")]
            if stem + ".json" in files:
                os.remove(os.path.join(d, stem + ".json"))


def graph_bom(ctx, g):
    """(root component, components by ref, dependencies by ref) of what the graph builds, without this machine's paths."""
    text = json.dumps(raw_bom(ctx, g)).replace("path+file://" + ctx.root + "/", "path+file:///")
    bom = json.loads(text)
    root = {k: v for k, v in bom["metadata"]["component"].items() if k != "components"}
    built = notices.tree_packages(ctx, g)
    comps = {c["bom-ref"]: c for c in [root] + bom.get("components", []) if (c["name"], c["version"]) in built}
    missing = built - {(c["name"], c["version"]) for c in comps.values()}
    if missing:
        notices.die("graph %s builds crates its SBOM lacks: %s" % (g.gid, ", ".join("%s %s" % m for m in sorted(missing))))
    for c in comps.values():
        # A local crate's download_url is a path in the checkout, which means nothing to a reader.
        if "purl" in c:
            c["purl"] = re.sub(r"\?download_url=file:.*", "", c["purl"])
    deps = {d["ref"]: [r for r in d.get("dependsOn", []) if r in comps] for d in bom.get("dependencies", []) if d["ref"] in comps}
    return root["bom-ref"], comps, deps


def product_bom(product, version, gids, graphs, stamp):
    comps, deps, targets, roots = {}, {}, {}, []
    all_targets = {notices.GRAPHS[i].target for i in gids if notices.GRAPHS[i].per_target}
    for gid in gids:
        root, gc, gd = graphs[gid]
        roots.append(root)
        g = notices.GRAPHS[gid]
        for ref, c in gc.items():
            # A crate that one graph only builds with and another ships is required.
            if ref not in comps or c.get("scope") == "required":
                comps[ref] = c
            targets.setdefault(ref, set()).update([g.target] if g.per_target else all_targets)
        for ref, on in gd.items():
            deps.setdefault(ref, set()).update(on)
    out = []
    for ref in sorted(comps):
        c = dict(comps[ref])
        if targets[ref] != all_targets:
            c["properties"] = c.get("properties", []) + [{"name": "restactd:target", "value": t} for t in sorted(targets[ref])]
        out.append(c)
    top = "%s@%s" % (product, version)
    deps[top] = set(roots)
    bom = {
        "bomFormat": "CycloneDX", "specVersion": SPEC_VERSION, "version": 1,
        "metadata": {
            "timestamp": stamp,
            "tools": [{"vendor": "CycloneDX", "name": "cargo-cyclonedx", "version": CDX_VERSION}],
            "component": {"type": "application", "bom-ref": top, "name": product, "version": version,
                          "externalReferences": [{"type": "vcs", "url": "https://github.com/restact/restactd"}]},
        },
        "components": out,
        "dependencies": [{"ref": r, "dependsOn": sorted(deps[r])} for r in sorted(deps)],
    }
    return with_serial(bom)


def with_serial(bom):
    """Derived from the content, so the same inputs give the same bytes; the attestation action refuses a document without one."""
    bom.pop("serialNumber", None)
    bom["serialNumber"] = "urn:uuid:%s" % uuid.uuid5(uuid.NAMESPACE_URL, json.dumps(bom, sort_keys=True))
    return bom


def write_bom(path, bom):
    with open(path, "w", encoding="utf-8") as f:
        json.dump(bom, f, indent=1, sort_keys=True)
        f.write("\n")


def image_packages(path):
    """The Debian packages of every platform in an OCI archive, from the status.d files a distroless base carries."""
    debs = {}
    with tarfile.open(path) as t:
        blob = lambda d: t.extractfile("blobs/" + d["digest"].replace(":", "/")).read()
        todo, manifests = json.load(t.extractfile("index.json"))["manifests"], []
        while todo:
            doc = json.loads(blob(todo.pop()))
            if "manifests" in doc:
                todo += doc["manifests"]
            else:
                manifests.append(doc)
        for m in manifests:
            stanzas, distro = [], ""
            for layer in m["layers"]:
                with tarfile.open(fileobj=io.BytesIO(blob(layer))) as lt:
                    for i in lt:
                        name = os.path.normpath(i.name).lstrip("/")
                        if not i.isfile():
                            continue
                        if name in ("etc/os-release", "usr/lib/os-release"):
                            got = re.search(r'^VERSION_ID="?([\w.]+)', lt.extractfile(i).read().decode(), re.M)
                            distro = got.group(1) if got else distro
                        elif os.path.dirname(name) == "var/lib/dpkg/status.d" and not name.endswith(".md5sums"):
                            stanzas.append(lt.extractfile(i).read().decode())
            if not stanzas or not distro:
                notices.die("an image in %s names no Debian release or no package" % os.path.basename(path))
            for s in stanzas:
                f = dict(re.findall(r"^(Package|Version|Architecture): *(\S+)", s, re.M))
                if len(f) != 3:
                    notices.die("a package record in %s lacks a name, a version or an architecture" % os.path.basename(path))
                purl = "pkg:deb/debian/%s@%s?arch=%s&distro=debian-%s" % (f["Package"], urllib.parse.quote(f["Version"], safe=""), f["Architecture"], distro)
                debs[purl] = {"type": "library", "bom-ref": purl, "name": f["Package"], "version": f["Version"], "purl": purl}
    return [debs[p] for p in sorted(debs)]


def image_bom(path, crates):
    """The crate SBOM of the image's flavour, without what only macOS builds, plus the image's Debian packages."""
    debs = image_packages(path)
    def shipped(c):
        only = [p["value"] for p in c.get("properties", []) if p["name"] == "restactd:target"]
        return not only or any("linux" in t for t in only)
    keep = [c for c in crates["components"] if shipped(c)]
    was = crates["metadata"]["component"]
    top = "%s:%s%s" % (IMAGE, was["version"], "-full" if was["name"].endswith("-full") else "")
    refs = {c["bom-ref"] for c in keep}
    deps = {top if d["ref"] == was["bom-ref"] else d["ref"]: [r for r in d["dependsOn"] if r in refs] for d in crates["dependencies"] if d["ref"] in refs | {was["bom-ref"]}}
    deps[top] = sorted(deps[top] + [d["bom-ref"] for d in debs])
    meta = dict(crates["metadata"], component=dict(was, **{"type": "container", "bom-ref": top, "name": IMAGE}))
    return with_serial(dict(crates, metadata=meta, components=sorted(keep + debs, key=lambda c: c["bom-ref"]),
                            dependencies=[{"ref": r, "dependsOn": deps[r]} for r in sorted(deps)]))


def usage():
    sys.stderr.write("usage: sbom.sh --version vX.Y.Z[-pre] --out DIR [--root DIR]\n       sbom.sh --image OCI.tar --crates SBOM --out FILE\n")
    sys.exit(2)


def main(argv):
    opts = {}
    if len(argv) % 2:
        usage()
    for k, v in zip(argv[::2], argv[1::2]):
        if k not in ("--version", "--out", "--root", "--image", "--crates") or k in opts:
            usage()
        opts[k] = v
    if "--image" in opts:
        if set(opts) != {"--image", "--crates", "--out"}:
            usage()
        try:
            with open(opts["--crates"], encoding="utf-8") as f:
                bom = image_bom(opts["--image"], json.load(f))
        except (notices.Refusal, OSError, tarfile.TarError) as e:
            sys.stderr.write("sbom: %s\n" % e)
            sys.exit(1)
        except (KeyError, ValueError, TypeError, AttributeError) as e:
            sys.stderr.write("sbom: the archive or the crate SBOM is malformed (%s: %s)\n" % (type(e).__name__, e))
            sys.exit(1)
        write_bom(opts["--out"], bom)
        return
    if "--crates" in opts:
        usage()
    if not opts.get("--out") or not re.fullmatch(VERSION_RE, opts.get("--version", "")):
        usage()
    tag, outdir = opts["--version"], opts["--out"]
    ctx = notices.Ctx(os.path.realpath(opts.get("--root") or os.path.dirname(os.path.dirname(HERE))))
    try:
        got = notices.run(["cargo-cyclonedx", "cyclonedx", "--version"], cwd=ctx.root).decode().split()
        if not got or got[-1] != CDX_VERSION:
            notices.die("cargo-cyclonedx %s is required, found %s" % (CDX_VERSION, got[-1] if got else "none"))
        epoch = os.environ.get("SOURCE_DATE_EPOCH") or subprocess.check_output(["git", "-C", ctx.root, "log", "-1", "--format=%ct"], text=True)
        stamp = datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        table, graphs, fetched = products(), {}, set()
        for gid in sorted({g for ids in table.values() for g in ids}):
            notices.cargo_fetch(ctx, [notices.GRAPHS[gid].manifest], fetched)
            graphs[gid] = graph_bom(ctx, notices.GRAPHS[gid])
        boms = {p: product_bom(p, tag[1:], ids, graphs, stamp) for p, ids in table.items()}
    except notices.Refusal as e:
        sys.stderr.write("sbom: %s\n" % e)
        sys.exit(1)
    os.makedirs(outdir, exist_ok=True)
    for p, bom in boms.items():
        write_bom(os.path.join(outdir, "%s-%s.cdx.json" % (p, tag)), bom)


if __name__ == "__main__":
    main(sys.argv[1:])
