#!/usr/bin/env node
// check-docs-anchors.selftest.mjs — self-tests for docs-site/scripts/check-docs-anchors.mjs .
//
// Zero dependencies beyond the guard's own, same shape as the four sibling suites: an exported
// `runSelfTests()`, a standalone `isMain` entry point, and a fixed EXPECTED_CASES pinned in both
// directions so a silently shrinking case list fails loudly.
//
//   node docs-site/scripts/check-docs-anchors.selftest.mjs
//
// ------------------------------------------------------------------------------------------
// HERMETIC BY CONSTRUCTION. Every case builds a throwaway repo under os.tmpdir() — a manifest and
// two or three Markdown files — spawns the CLI against it, and deletes it. Case 8 is the only one
// that touches the real checkout, and it is read-only.
//
// ------------------------------------------------------------------------------------------
// THE CONTRACT THIS FILE PINS
// ------------------------------------------------------------------------------------------
//   - The scan set is the manifest's `.md` `src` entries — the pages that become public.
//   - Every `](<target>#<fragment>)` in a scanned file resolves against github-slugger slugs of
//     `<target>`'s headings; `<target>` empty means the file itself.
//   - GITHUB-SLUGGER EXACT (/): no repeat-collapse, no trim. `## M24a — Reach` slugs to
//     `m24a--reach`, double hyphen kept. Case 2 is the whole point of the guard: an anchor built
//     by the *collapsing* algorithm the plan text once described must FAIL.
//   - Duplicate headings get GitHub's `-1` suffix (case 3).
//   - A URL fragment and a non-Markdown target are skipped (case 5) — neither has headings.
//   - Fenced code is skipped on both sides: a heading inside a fence is not a heading, a link
//     inside a fence is not a reference (case 6).
//   - An unsynced target IS checked — that is the class no other guard can see (case 1 links to a
//     file the manifest never syncs).
//   - Exit 0 silently when everything resolves (case 4, the negative control); exit 1 with
//     `file:line`, the target and the fragment otherwise.
//   - A vacuous scan is a violation (case 7), the house rule the sibling guards follow.
//   - An inline code span is prose ABOUT the syntax, not a reference (case 9) — the guard's own
//     row in docs/development.md writes the pattern it matches, and the first real run reported
//     that documentation as a broken link. The case carries a negative control so "skip inline
//     code" can never widen into "skip the line".
export const EXPECTED_CASES = 9;

import { mkdtempSync, mkdirSync, writeFileSync, rmSync, existsSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "..", "..");
const cliPath = path.join(here, "check-docs-anchors.mjs");

function freshRoot(files, manifest) {
  const root = mkdtempSync(path.join(os.tmpdir(), "check-docs-anchors-"));
  for (const [rel, body] of Object.entries(files)) {
    const file = path.join(root, rel);
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, body);
  }
  mkdirSync(path.join(root, "docs-site"), { recursive: true });
  writeFileSync(
    path.join(root, "docs-site", "content.manifest.json"),
    JSON.stringify(manifest, null, 2),
  );
  return root;
}

function cleanup(root) {
  rmSync(root, { recursive: true, force: true });
}

function runCli(args) {
  if (!existsSync(cliPath)) {
    throw new Error(`docs-site/scripts/check-docs-anchors.mjs does not exist — the guard is missing`);
  }
  return spawnSync("node", [cliPath, ...args], { encoding: "utf8" });
}

function assert(cond, message) {
  if (!cond) throw new Error(message);
}

function combined(result) {
  return `${result.stdout ?? ""}${result.stderr ?? ""}`;
}

const MANIFEST = [{ src: "docs/page.md", slug: "page", group: "G", order: 1, label: "Page" }];

export async function runSelfTests() {
  const failures = [];
  let total = 0;

  async function check(name, fn) {
    total += 1;
    try {
      await fn();
    } catch (err) {
      failures.push(`${name}: ${err.message}`);
    }
  }

  // ============================================================================================
  // 1. a stale anchor into an UNSYNCED target -> exit 1 (the class starlight-links-validator
  //    structurally cannot see: the target never reaches the site at all)
  // ============================================================================================
  await check("1. a stale anchor into a file the manifest does not sync -> exit 1 naming it", async () => {
    const root = freshRoot(
      {
        "docs/page.md": "# Page\n\nSee [the record](../notes/history.md#lessons-learned).\n",
        "notes/history.md": "# History\n\n## Lessons\n\nbody\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      const out = combined(result);
      assert(out.includes("docs/page.md:3"), `expected file:line, got:\n${out}`);
      assert(out.includes("lessons-learned"), `expected the fragment named, got:\n${out}`);
      assert(out.includes("notes/history.md"), `expected the target named, got:\n${out}`);
    } finally {
      cleanup(root);
    }
  });

  // ============================================================================================
  // 2. /: github-slugger is EXACT — the collapsing algorithm the plan once described
  //    produces `m24a-reach`, and that must FAIL against the real `m24a--reach`
  // ============================================================================================
  await check("2. a repeat-collapsed anchor fails; the github-slugger-exact double hyphen passes", async () => {
    const target = "# Milestones\n\n## M24a — Reach\n\nbody\n";
    const bad = freshRoot(
      { "docs/page.md": "# Page\n\n[m](../milestones.md#m24a-reach)\n", "milestones.md": target },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", bad]);
      assert(
        result.status === 1,
        `a collapsed anchor must fail — github-slugger does NOT collapse repeats. Got ${result.status} (${combined(result)})`,
      );
      assert(
        combined(result).includes("m24a--reach"),
        `expected the real anchor suggested, got:\n${combined(result)}`,
      );
    } finally {
      cleanup(bad);
    }
    const good = freshRoot(
      { "docs/page.md": "# Page\n\n[m](../milestones.md#m24a--reach)\n", "milestones.md": target },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", good]);
      assert(
        result.status === 0,
        `the github-slugger-exact anchor must pass, got ${result.status} (${combined(result)})`,
      );
    } finally {
      cleanup(good);
    }
  });

  // ============================================================================================
  // 3. duplicate headings carry GitHub's -1 suffix (one slugger per target file)
  // ============================================================================================
  await check("3. a duplicate heading resolves at its -1 suffix, and only there", async () => {
    const files = {
      "docs/page.md": "# Page\n\n[a](../t.md#notes-1)\n",
      "t.md": "# T\n\n## Notes\n\na\n\n## Notes\n\nb\n",
    };
    const root = freshRoot(files, MANIFEST);
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 0, `expected #notes-1 to resolve, got ${result.status} (${combined(result)})`);
    } finally {
      cleanup(root);
    }
    const root2 = freshRoot(
      { ...files, "docs/page.md": "# Page\n\n[a](../t.md#notes-2)\n" },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", root2]);
      assert(result.status === 1, `#notes-2 does not exist and must fail, got ${result.status}`);
    } finally {
      cleanup(root2);
    }
  });

  // ============================================================================================
  // 4. negative control: a corpus whose anchors all resolve -> exit 0, silent
  // ============================================================================================
  await check("4. every anchor resolving -> exit 0 with no output (negative control)", async () => {
    const root = freshRoot(
      {
        "docs/page.md":
          "# Page\n\n## Inside\n\n[self](#inside) and [other](../t.md#a-real-heading).\n",
        "t.md": "# T\n\n## A real heading\n\nbody\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 0, `expected exit 0, got ${result.status} (${combined(result)})`);
      assert(combined(result).trim() === "", `expected silence, got:\n${combined(result)}`);
    } finally {
      cleanup(root);
    }
  });

  // ============================================================================================
  // 5. a URL fragment and a non-Markdown target are skipped, not guessed at
  // ============================================================================================
  await check("5. external URLs and non-Markdown targets are skipped -> exit 0", async () => {
    const root = freshRoot(
      {
        "docs/page.md":
          "# Page\n\n[web](https://example.invalid/x#frag) [code](../src/main.rs#L20) [j](../a.json#x)\n",
        "src/main.rs": "fn main() {}\n",
        "a.json": "{}\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 0, `expected exit 0, got ${result.status} (${combined(result)})`);
    } finally {
      cleanup(root);
    }
  });

  // ============================================================================================
  // 6. fenced code is skipped on BOTH sides
  // ============================================================================================
  await check("6. a link inside a fence is not a reference; a # inside a fence is not a heading", async () => {
    // (a) a bad-looking link inside a fence must NOT be reported
    const a = freshRoot(
      {
        "docs/page.md": "# Page\n\n```md\n[x](../t.md#never-exists)\n```\n",
        "t.md": "# T\n\n## Real\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", a]);
      assert(result.status === 0, `a fenced link must be ignored, got ${result.status} (${combined(result)})`);
    } finally {
      cleanup(a);
    }
    // (b) a "heading" that only exists inside the TARGET's fence must NOT satisfy an anchor
    const b = freshRoot(
      {
        "docs/page.md": "# Page\n\n[x](../t.md#fake)\n",
        "t.md": "# T\n\n```sh\n## Fake\n```\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", b]);
      assert(
        result.status === 1,
        `a # inside the target's fence is not a heading and must not satisfy an anchor, got ${result.status}`,
      );
    } finally {
      cleanup(b);
    }
  });

  // ============================================================================================
  // 7. non-vacuity: a manifest with no Markdown sources is a violation, never a silent pass
  // ============================================================================================
  await check("7. an empty scan set is exit 1, not a vacuous pass", async () => {
    const root = freshRoot({ "docs/page.md": "# Page\n" }, []);
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1 for an empty scan set, got ${result.status}`);
      assert(
        /vacuous|no Markdown sources/i.test(combined(result)),
        `expected the emptiness named, got:\n${combined(result)}`,
      );
    } finally {
      cleanup(root);
    }
  });

  // ============================================================================================
  // 9. an inline code span is prose about the syntax, not a reference (+ negative control)
  // ============================================================================================
  await check("9. a link inside an inline code span is skipped; the same link outside one is not", async () => {
    const target = { "t.md": "# T\n\n## Real\n" };
    const skipped = freshRoot(
      {
        ...target,
        "docs/page.md":
          "# Page\n\nThe guard matches `](<file>.md#<fragment>)` and `](../t.md#never)` in prose.\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", skipped]);
      assert(
        result.status === 0,
        `a link inside an inline code span is documentation, not a reference; got ${result.status} (${combined(result)})`,
      );
    } finally {
      cleanup(skipped);
    }
    // NEGATIVE CONTROL: the same link, same line, OUTSIDE the code span, must still be caught —
    // "skip inline code" must never widen into "skip any line that contains inline code".
    const caught = freshRoot(
      {
        ...target,
        "docs/page.md": "# Page\n\nSee `--root` and [x](../t.md#never).\n",
      },
      MANIFEST,
    );
    try {
      const result = runCli(["--root", caught]);
      assert(
        result.status === 1,
        `a real link sharing a line with an inline code span must still be checked, got ${result.status}`,
      );
      assert(combined(result).includes("#never"), `expected the fragment named, got:\n${combined(result)}`);
    } finally {
      cleanup(caught);
    }
  });

  // ============================================================================================
  // 8. the REAL repository corpus passes (read-only)
  // ============================================================================================
  await check("8. the real repo's synced pages have no unresolved anchors", async () => {
    const result = runCli(["--root", repoRoot]);
    assert(
      result.status === 0,
      `the real corpus must be clean; got ${result.status}:\n${combined(result)}`,
    );
  });

  // ============================================================================================
  if (total !== EXPECTED_CASES) {
    failures.push(
      `CASE COUNT: ran ${total} case(s), EXPECTED_CASES declares ${EXPECTED_CASES}. Move the ` +
        `constant in the same change that adds or removes a case — a silent shrink is exactly ` +
        `how a guard stops guarding.`,
    );
  }

  return { failures, total };
}

const isMain = process.argv[1] && import.meta.url === `file://${process.argv[1]}`;
if (isMain) {
  const { failures, total } = await runSelfTests();
  if (failures.length > 0) {
    console.error(`self-test: ${failures.length}/${total} case(s) FAILED`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log(`self-test: ${total}/${total} case(s) passed`);
  process.exit(0);
}
