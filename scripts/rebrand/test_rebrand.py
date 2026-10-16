# scripts/rebrand/test_rebrand.py
import json, subprocess, sys, tempfile, unittest
from pathlib import Path

TOOL = Path(__file__).with_name("rebrand.py")

def sh(*a, cwd):
    return subprocess.run(a, cwd=cwd, capture_output=True, text=True)

class RebrandTest(unittest.TestCase):
    def setUp(self):
        self.d = Path(tempfile.mkdtemp())
        files = {
            "README.md": "REST/ACT and REST/ACT/VIEW. Run restact-host or use restact_host::run.\n"
                         "See restact-host-config-deploy and restact-hosts. RESTACT_BIND stays. x-restact stays.\n",
            "wit/world.wit": "// REST/ACT plugin contract\n",
            "docs/design/restact-visual-identity.md": "REST/ACT was the old name\n",
            "bin.dat": "REST/ACT\0binary",
            "links.md": "https://github.com/stackumi/restact/issues/1 github.com/stackumi/restact-specs "
                        "ghcr.io/stackumi/restact:latest stackumi/restact#5\n",
            "crlf.md": "REST/ACT\r\n",
        }
        for p, t in files.items():
            f = self.d / p; f.parent.mkdir(parents=True, exist_ok=True); f.write_bytes(t.encode())
        (self.d / "untracked.md").write_text("REST/ACT\n")
        cfg = json.loads((TOOL.parent / "restact.json").read_text())
        (self.d / "cfg.json").write_text(json.dumps(cfg))
        sh("git", "init", "-q", cwd=self.d)
        sh("git", "add", *files.keys(), cwd=self.d)   # cfg.json stays untracked, as the real config is excluded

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

    def test_excludes_frozen_wit_design_binary_untracked(self):
        self.run_tool("--set", "prose", "--set", "crate", "--apply")
        self.assertEqual(self.read("wit/world.wit"), "// REST/ACT plugin contract\n")
        self.assertEqual(self.read("docs/design/restact-visual-identity.md"), "REST/ACT was the old name\n")
        self.assertEqual((self.d / "bin.dat").read_bytes(), b"REST/ACT\0binary")
        self.assertEqual(self.read("untracked.md"), "REST/ACT\n")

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
        self.run_tool("--set", "prose", "--apply")
        out = self.d.parent / (self.d.name + "-triage.txt")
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

if __name__ == "__main__":
    unittest.main()
