# scripts/rebrand/test_rebrand.py
import json, os, shutil, subprocess, sys, tempfile, unittest
from pathlib import Path

TOOL = Path(__file__).with_name("rebrand.py")

def sh(*a, cwd):
    return subprocess.run(a, cwd=cwd, capture_output=True, text=True)

class RebrandTest(unittest.TestCase):
    def setUp(self):
        self.d = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.d, ignore_errors=True)   # restact#535: no fixture repo left in /tmp
        files = {
            "README.md": "REST/ACT and REST/ACT/VIEW. Run restact-host or use restact_host::run.\n"
                         "See restact-host-config-deploy and restact-hosts. RESTACT_BIND stays. x-restact stays.\n",
            "wit/world.wit": "// REST/ACT plugin contract\n",
            "docs/design/restact-visual-identity.md": "REST/ACT was the old name\n",
            "bin.dat": "REST/ACT\0binary",
            "links.md": "https://github.com/stackumi/restact/issues/1 github.com/stackumi/restact-specs "
                        "ghcr.io/stackumi/restact:latest stackumi/restact#5\n",
            "crlf.md": "REST/ACT\r\n",
            "sdk/rust/wit/world.wit": "// REST/ACT plugin contract\n",
            "wit/object.wit": "/// See spec/concepts.md for REST/ACT\n",
            "examples/a/src/bindings.rs": "// REST/ACT generated spec/concepts.md restact-host\n",
            ".gitignore": "!/spec/concepts.md\n",
            "plugins/restact-client/skills/restact-publish-verbs/references/templates/hello.js": "// REST/ACT\n",
            "tag.md": "guest tag restact-host-error here\n",
            "refs.md": "REPO=\"stackumi/restact\"\n/plugin marketplace add stackumi/restact\n"
                       "gh issue create -R stackumi/restact\n[stackumi/restact] stackumi/restact-specs "
                       "stackumi/restact-site stackumi/restact-sdk\n",
            "title.md": "title: REST/ACT: the protocol\n",
            "ref.md": "see spec/concepts.md and ../spec/draft-byrd-restact-protocol-00.md\n",
            "run.log": "REST/ACT\n",
        }
        for p, t in files.items():
            f = self.d / p; f.parent.mkdir(parents=True, exist_ok=True); f.write_bytes(t.encode())
        (self.d / "untracked.md").write_text("REST/ACT\n")
        cfg = json.loads((TOOL.parent / "restact.json").read_text())
        (self.d / "cfg.json").write_text(json.dumps(cfg))
        sh("git", "init", "-q", cwd=self.d)
        sh("git", "add", *files.keys(), cwd=self.d)   # cfg.json stays untracked, as the real config is excluded
        sh("git", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "base", cwd=self.d)

    def run_tool(self, *args):
        return sh(sys.executable, str(TOOL), "--config", "cfg.json", "--root", ".", *args, cwd=self.d)

    def read(self, p): return (self.d / p).read_bytes().decode()

    def test_prose_leaves_view_and_identifiers_untouched(self):
        self.run_tool("--set", "prose", "--apply")
        t = self.read("README.md")
        self.assertIn("REST:ACT and REST/ACT/VIEW.", t)   # VIEW is hand-edited (D7), never REST:ACT/VIEW
        self.assertNotIn("REST:ACT/VIEW", t)
        for keep in ("RESTACT_BIND", "x-restact", "restact-host"):
            self.assertIn(keep, t)

    def test_report_flags_view_for_hand_edit(self):
        self.run_tool("--set", "prose", "--apply")
        r = self.run_tool("--set", "prose", "--report")
        self.assertIn("README.md:1:", r.stdout)

    def test_crate_lookaheads(self):
        self.run_tool("--set", "crate", "--apply")
        t = self.read("README.md")
        self.assertIn("Run restactd or use restactd::run.", t)
        self.assertIn("restact-host-config-deploy", t)   # skill dir name untouched
        self.assertIn("restact-hosts", t)                # plural left for the report

    def test_wit_comments_rewritten_design_binary_untracked_excluded(self):
        self.run_tool("--set", "prose", "--set", "crate", "--set", "urls", "--set", "specpaths", "--apply")
        self.assertEqual(self.read("wit/world.wit"), "// REST:ACT plugin contract\n")   # wit/ is rewritten like any path (f83764fa, ADR-0116)
        self.assertEqual(self.read("docs/design/restact-visual-identity.md"), "REST/ACT was the old name\n")
        self.assertEqual((self.d / "bin.dat").read_bytes(), b"REST/ACT\0binary")
        self.assertEqual(self.read("untracked.md"), "REST/ACT\n")
        # The tool does not tell comments from code, so these files are rewritten like any other.
        self.assertEqual(self.read("sdk/rust/wit/world.wit"), "// REST:ACT plugin contract\n")
        self.assertEqual(self.read("wit/object.wit"), "/// See https://github.com/stackumi/restact-specs/blob/main/concepts.md for REST:ACT\n")
        self.assertEqual(self.read("examples/a/src/bindings.rs"), "// REST:ACT generated https://github.com/stackumi/restact-specs/blob/main/concepts.md restactd\n")
        self.assertEqual(self.read(".gitignore"), "!/spec/concepts.md\n")   # left boundary
        self.assertEqual(self.read("run.log"), "REST/ACT\n")
        self.assertEqual(self.read("plugins/restact-client/skills/restact-publish-verbs/references/templates/hello.js"), "// REST/ACT\n")

    def test_specpaths_rewrites_plain_refs(self):
        self.run_tool("--set", "specpaths", "--apply")
        t = self.read("ref.md")
        self.assertIn("restact-specs/blob/main/concepts.md", t)
        self.assertIn("restact-specs/blob/main/draft-byrd-restact-protocol-00.md", t)
        self.assertNotIn("https://github.com/stackumi/restact-specs/blob/main/https", t)

    def test_urls_bare_slug(self):
        self.run_tool("--set", "urls", "--apply")
        t = self.read("refs.md")
        self.assertIn('REPO="stackumi/restactd"', t)
        self.assertIn("marketplace add stackumi/restactd\n", t)
        self.assertIn("-R stackumi/restactd\n", t)
        self.assertIn("[stackumi/restactd]", t)
        for keep in ("stackumi/restact-specs", "stackumi/restact-site", "stackumi/restact-sdk"):
            self.assertIn(keep, t)
        self.assertNotIn("restactdd", t)
        before = t
        self.run_tool("--set", "urls", "--apply")
        self.assertEqual(self.read("refs.md"), before)

    def test_crate_report_skips_guest_error_tag(self):
        self.run_tool("--set", "crate", "--apply")
        self.assertIn("restact-host-error", self.read("tag.md"))
        self.assertNotIn("tag.md", self.run_tool("--set", "crate", "--report").stdout)

    def test_prose_rewrites_markup_wordmark(self):
        (self.d / "m.html").write_text('<a>REST<b>/</b>ACT</a>\n'); sh("git", "add", "m.html", cwd=self.d)
        self.run_tool("--set", "prose", "--apply")
        self.assertEqual(self.read("m.html"), '<a>REST<b>:</b>ACT</a>\n')

    def test_report_flags_rest_act_colon(self):
        self.run_tool("--set", "prose", "--apply")
        self.assertIn("title.md:1:", self.run_tool("--set", "prose", "--report").stdout)

    def test_stackumi_config_excludes_logs(self):
        cfg = TOOL.parent / "stackumi.json"
        (self.d / "bench.log").write_text("REST/ACT\n"); (self.d / "docs").mkdir(exist_ok=True)
        (self.d / "docs/x.log").write_text("REST/ACT\n")
        sh("git", "add", "bench.log", "docs/x.log", cwd=self.d)
        r = sh(sys.executable, str(TOOL), "--config", str(cfg), "--root", ".", "--set", "prose", "--apply", cwd=self.d)
        self.assertEqual(self.read("bench.log"), "REST/ACT\n"); self.assertEqual(self.read("docs/x.log"), "REST/ACT\n")
        self.assertIn("REST:ACT", self.read("README.md"))
        r = sh(sys.executable, str(TOOL), "--config", str(cfg), "--root", ".", "--set", "urls", "--apply", cwd=self.d)
        self.assertIn("stackumi/restactd", self.read("refs.md"))
        self.assertIn("stackumi/restact-specs", self.read("refs.md"))

    def test_vendored_manifest_dests_excluded(self):
        manifest = (TOOL.parents[2] / "plugins/tools/vendored.manifest").read_text()
        cfg = json.loads((TOOL.parent / "restact.json").read_text())["exclude"]
        import fnmatch
        for l in manifest.splitlines():
            if "->" in l and not l.startswith("#"):
                dest = l.split("->")[1].split()[0]
                self.assertTrue(any(fnmatch.fnmatchcase(dest, g) for g in cfg), dest)

    def test_bridge_set_orders_identifiers_before_bare_name(self):
        (self.d / "b.md").write_text(
            "VerbsmithServer VerbsmithConfig VERBSMITH_LISTEN verbsmith_listen verbsmith-bridge "
            "verbsmith-bootstrap.sh verbsmith-pins.env verbsmith.bridge.x verbsmith:spec/openapi "
            "CARGO_BIN_EXE_verbsmith cargo build -p verbsmith Verbsmith\n")
        sh("git", "add", "b.md", cwd=self.d)
        self.assertEqual(self.run_tool("--set", "bridge", "--check").returncode, 1)
        self.run_tool("--set", "bridge", "--apply")
        self.assertEqual(self.read("b.md"),
            "BridgeServer BridgeConfig RESTACT_MCP_LISTEN restact_mcp_listen mcp-bridge "
            "restact-mcp-bootstrap.sh restact-mcp-pins.env mcp.bridge.x restact-mcp:spec/openapi "
            "CARGO_BIN_EXE_restact-mcp cargo build -p restact-mcp restact-mcp\n")
        self.assertEqual(self.run_tool("--set", "bridge", "--check").returncode, 0)
        self.assertEqual(self.run_tool("--set", "bridge", "--report").stdout.strip().split()[-1], "0")

    def test_crlf_preserved(self):
        self.run_tool("--set", "prose", "--apply")
        self.assertEqual((self.d / "crlf.md").read_bytes(), b"REST:ACT\r\n")

    def test_idempotent_and_check(self):
        self.assertEqual(self.run_tool("--set", "prose", "--check").returncode, 1)
        self.run_tool("--set", "prose", "--apply")
        before = self.read("README.md")
        r = self.run_tool("--set", "prose", "--apply")
        self.assertEqual(self.read("README.md"), before)
        self.assertIn("TOTAL\t0\t0", r.stdout)
        self.assertEqual(self.run_tool("--set", "prose", "--check").returncode, 0)

    def test_urls(self):
        self.run_tool("--set", "urls", "--apply")
        t = self.read("links.md")
        self.assertIn("github.com/stackumi/restactd/issues/1", t)
        self.assertIn("github.com/stackumi/restact-specs", t)
        self.assertIn("ghcr.io/stackumi/restactd:latest", t)
        self.assertIn("stackumi/restactd#5", t)

    def test_report_lists_residuals_only(self):
        self.run_tool("--set", "crate", "--apply")
        r = self.run_tool("--set", "crate", "--report")
        self.assertIn("README.md:2:", r.stdout)          # restact-hosts residual
        self.assertNotIn("wit/world.wit", r.stdout)

    def test_triage_pack(self):
        (self.d / "src").mkdir()
        (self.d / "src/lib.rs").write_text('// REST/ACT comment\nfn t() -> &str {\n    "REST/ACT service"\n}\n')
        (self.d / "bad.json").write_text('{"a": "REST/ACT"\n')   # invalid before AND after
        (self.d / "ok.json").write_text('{"a": "REST/ACT"}\n')
        sh("git", "add", "src/lib.rs", "bad.json", "ok.json", cwd=self.d)
        sh("git", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "more", cwd=self.d)
        self.run_tool("--set", "prose", "--apply")
        sh("git", "add", "-A", "src", "bad.json", "ok.json", cwd=self.d)   # staged changes are still triaged
        out = self.d.parent / (self.d.name + "-triage.txt")
        self.addCleanup(lambda: out.unlink(missing_ok=True))
        r = self.run_tool("--set", "prose", "--triage", str(out))
        pack = out.read_text()
        for sec in ("== CENSUS", "== BUCKETS", "== SAMPLE", "== RISKY", "== VALIDATION"):
            self.assertIn(sec, pack)
        self.assertIn("-REST/ACT", pack)
        self.assertIn("+REST:ACT", pack)
        self.assertIn("--- src/lib.rs:3 [risky:rs]", pack)        # string literal: risky, with context
        self.assertIn('>    3 |     "REST:ACT service"', pack)
        self.assertNotIn("--- src/lib.rs:1 ", pack)               # comment: sample pool, not risky
        self.assertIn("bad.json [json] (pre-existing)", pack)
        self.assertNotIn("ok.json [json]", pack)
        self.assertEqual(r.returncode, 0)                          # pre-existing failures don't fail triage
        self.assertIn("TRIAGE\t", r.stdout)

    def test_triage_ignores_user_diff_prefix_config(self):
        # A developer's `diff.mnemonicPrefix=true` rewrites `+++ b/` to `+++ w/`/`i/`, which silently
        # empties the triage pack (0 changed lines). The tool must not depend on the user's git config.
        (self.d / "src").mkdir()
        (self.d / "src/lib.rs").write_text('fn t() -> &str {\n    "REST/ACT service"\n}\nfn u() -> &str {\n    "REST/ACT too"\n}\n')
        (self.d / ".gitattributes").write_text("*.rs diff=conv\n")
        sh("git", "add", "src/lib.rs", ".gitattributes", cwd=self.d)
        sh("git", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "more", cwd=self.d)
        self.run_tool("--set", "prose", "--apply")
        out = self.d.parent / (self.d.name + "-triage2.txt")
        self.addCleanup(lambda: out.unlink(missing_ok=True))
        # Also a diff.external, a textconv driver and diff.interHunkContext: each would change what the parse sees.
        cfg = [("diff.mnemonicPrefix", "true"), ("diff.external", "/bin/false"),
               ("diff.conv.textconv", "sh -c 'echo converted' --"), ("diff.interHunkContext", "5")]
        env = dict(os.environ, GIT_CONFIG_COUNT=str(len(cfg)))
        for i, (k, v) in enumerate(cfg): env[f"GIT_CONFIG_KEY_{i}"] = k; env[f"GIT_CONFIG_VALUE_{i}"] = v
        subprocess.run([sys.executable, str(TOOL), "--config", "cfg.json", "--root", ".", "--set", "prose",
                        "--triage", str(out)], cwd=self.d, env=env, capture_output=True, text=True)
        pack = out.read_text()
        self.assertIn("--- src/lib.rs:2 [risky:rs]", pack)
        self.assertIn("--- src/lib.rs:5 [risky:rs]", pack)

if __name__ == "__main__":
    unittest.main()
