#!/usr/bin/env node
// check-images.selftest.mjs — self-tests for docs-site/scripts/check-images.mjs.
//
// Zero dependencies, same shape as scripts/sync-content.selftest.mjs: an exported
// `runSelfTests()`, a standalone `isMain` entry point, and a fixed EXPECTED_CASES pinned in both
// directions so a silently shrinking case list fails loudly.
//
//   node docs-site/scripts/check-images.selftest.mjs
//
// ------------------------------------------------------------------------------------------
// HERMETIC BY CONSTRUCTION. Every fixture-driven case copies the checked-in mini-tree at
// docs-site/scripts/fixtures/images/base/** into a fresh os.tmpdir() directory, mutates it as the case
// needs (adding an oversized binary, an empty-alt line, a dangling reference), spawns the CLI
// against that copy, and deletes the copy when done. The two "REAL repo" cases are the only ones
// that touch the actual checkout, and they are read-only.
//
// ------------------------------------------------------------------------------------------
// THE CONTRACT THIS FILE PINS (docs-site/scripts/check-images.mjs does not exist yet — this IS the spec)
// ------------------------------------------------------------------------------------------
//   CLI: node docs-site/scripts/check-images.mjs [--root <repo>] [--max-still-bytes 409600]
//        [--max-motion-bytes 8388608]
//     - `root` defaults to the repo root (two levels up from docs-site/scripts); `docs/**` under it is
//       scanned.
//     - Still images (`*.png`, `*.jpg`, `*.jpeg`, `*.svg`) found anywhere under `<root>/docs/**`
//       whose byte size exceeds `--max-still-bytes` are a violation: stderr names the file
//       (repo-relative path) and its size in bytes.
//     - Motion media (`*.gif`, `*.mp4`, `*.webm`) is checked against a SEPARATE, larger budget
//       (`--max-motion-bytes`) — never the still budget. A GIF at 1 MB is well under 8 MB and must
//       pass; a GIF at 9 MB must fail.
//     - Every Markdown image reference `![alt](target)` in `<root>/docs/**/*.{md,mdx}` is checked:
//       empty `alt` ("![](x.png)") is a violation naming `file:line`; a `target` that does not
//       resolve to an existing file (relative to the referencing file's own directory) is a
//       violation naming `file:line` and the missing target.
//     - Exit 0 with no output when nothing is wrong. Exit 1, with one violation described per
//       line on stderr, otherwise. A `--root` that does not resolve to an existing `docs/` is non-vacuity's job here: a
//       vacuous pass is a defect, so a missing/empty scan set is exit 1 naming the directory —
//       this is a real filesystem-typo/CI-misconfiguration shape, not a contrived one.
//
// ==============================================================================================
// THE DECLARED CASE COUNT
// ==============================================================================================
// EXPECTED_CASES is the count, asserted in BOTH directions at the end of the run. What the cases
// cover: the brief's Step 1 check-images bullet (oversized still, motion under budget — a positive
// control that the two budgets are separate — motion over budget, empty alt, missing reference, a
// clean fixture as the negative control, the real repo tree), the non-vacuity pin (a nonexistent
// --root) and the non-numeric-budget pin, and one case for the markdown file OUTSIDE docs/** that is checked (README.md)
// plus a negative control where it does not exist.
export const EXPECTED_CASES = 13;

import {
  mkdtempSync,
  cpSync,
  rmSync,
  mkdirSync,
  writeFileSync,
  appendFileSync,
  existsSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "..", ".."); // docs-site/scripts -> site -> repo root
const fixtureBase = path.join(here, "fixtures", "images", "base");
const cliPath = path.join(here, "check-images.mjs");

// --- fixture helpers --------------------------------------------------------------------------

function freshRoot() {
  const dir = mkdtempSync(path.join(os.tmpdir(), "check-images-fixture-"));
  cpSync(fixtureBase, dir, { recursive: true });
  return dir;
}

function cleanup(root) {
  rmSync(root, { recursive: true, force: true });
}

/** Write a file of exactly `bytes` length, filled with an innocuous repeating byte. */
function writeSized(file, bytes) {
  mkdirSync(path.dirname(file), { recursive: true });
  writeFileSync(file, Buffer.alloc(bytes, 0x00));
}

function runCli(args) {
  if (!existsSync(cliPath)) {
    const err = new Error(
      `docs-site/scripts/check-images.mjs does not exist yet — the guard is not implemented`,
    );
    err.guardMissing = true;
    throw err;
  }
  return spawnSync("node", [cliPath, ...args], { encoding: "utf8" });
}

function assert(cond, message) {
  if (!cond) throw new Error(message);
}

function combined(result) {
  return `${result.stdout ?? ""}${result.stderr ?? ""}`;
}

// ------------------------------------------------------------------------------------------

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

  // ==============================================================================================
  // 1. oversized still (500 KB PNG) -> exit 1, naming the file and its size
  // ==============================================================================================
  await check("1. a 500 KB still image exceeds the 400 KB still budget -> exit 1 naming file + size", async () => {
    const root = freshRoot();
    try {
      const big = path.join(root, "docs", "images", "oversized-still.png");
      writeSized(big, 500 * 1024);
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      const out = combined(result);
      assert(out.includes("oversized-still.png"), `expected the offending file named, got:\n${out}`);
      assert(out.includes("512000") || out.includes("500"), `expected the byte size reported, got:\n${out}`);
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 2. a 1 MB GIF is motion media, not a still -> exit 0 (the two budgets are separate)
  // ==============================================================================================
  await check("2. a 1 MB GIF is checked against the motion budget, not the still budget -> exit 0", async () => {
    const root = freshRoot();
    try {
      const gif = path.join(root, "docs", "images", "demo", "clip.gif");
      writeSized(gif, 1 * 1024 * 1024);
      const result = runCli(["--root", root]);
      assert(
        result.status === 0,
        `expected exit 0 (a 1 MB GIF is under the 8 MB motion budget and must never be measured ` +
          `against the 400 KB still budget), got ${result.status} (${combined(result)})`,
      );
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 3. a 9 MB GIF exceeds the motion budget -> exit 1
  // ==============================================================================================
  await check("3. a 9 MB GIF exceeds the 8 MB motion budget -> exit 1", async () => {
    const root = freshRoot();
    try {
      const gif = path.join(root, "docs", "images", "demo", "too-big.gif");
      writeSized(gif, 9 * 1024 * 1024);
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      assert(combined(result).includes("too-big.gif"), `expected the offending file named, got:\n${combined(result)}`);
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 4. empty alt text -> exit 1 naming file:line
  // ==============================================================================================
  await check("4. an empty alt text ![](x.png) -> exit 1 naming file:line", async () => {
    const root = freshRoot();
    try {
      const doc = path.join(root, "docs", "guide.md");
      appendFileSync(doc, "\n![](images/ok.png)\n", "utf8");
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      const out = combined(result);
      assert(
        /guide\.md:\d+/.test(out),
        `expected the violation to name a file:line for the empty-alt image, got:\n${out}`,
      );
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 5. a reference to a missing image -> exit 1 naming file:line and the missing target
  // ==============================================================================================
  await check("5. a markdown image reference to a missing file -> exit 1 naming file:line + target", async () => {
    const root = freshRoot();
    try {
      const doc = path.join(root, "docs", "guide.md");
      appendFileSync(doc, "\n![a broken reference](images/does-not-exist.png)\n", "utf8");
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      const out = combined(result);
      assert(/guide\.md:\d+/.test(out), `expected a file:line, got:\n${out}`);
      assert(out.includes("does-not-exist.png"), `expected the missing target named, got:\n${out}`);
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 6. clean fixture -> exit 0 (negative control: this fixture must stay green forever)
  // ==============================================================================================
  await check("6. a clean fixture tree (in-budget images, non-empty alt, resolvable refs) -> exit 0", async () => {
    const root = freshRoot();
    try {
      const result = runCli(["--root", root]);
      assert(
        result.status === 0,
        `expected exit 0 on the untouched base fixture, got ${result.status} (${combined(result)})`,
      );
    } finally {
      cleanup(root);
    }
  });

  // ==============================================================================================
  // 7. the REAL repo's docs/images/** and docs/**/*.md
  // ==============================================================================================
  // Run against the real checkout with no fixture substitution, so a regression anywhere under
  // docs/ is caught the same way CI would catch it. A failure here is a real finding, never
  // grounds for a waiver in this selftest.
  await check("7. REAL repo docs/images/** and docs/**/*.md -> exit 0", async () => {
    const result = runCli(["--root", repoRoot]);
    assert(
      result.status === 0,
      `expected exit 0 against the real repo got ` +
        `${result.status}:\n${combined(result)}`,
    );
  });

  // ==============================================================================================
  // 8. I1: a nonexistent --root -> exit 1 naming the directory (non-vacuity)
  // ==============================================================================================
  await check("8. a nonexistent --root -> exit 1 naming the directory (non-vacuity)", async () => {
    const bogus = path.join(os.tmpdir(), "check-images-does-not-exist-" + process.pid);
    const result = runCli(["--root", bogus]);
    assert(
      result.status === 1,
      `expected exit 1 — a missing root's docs/ has nothing to scan, and "nothing to scan" is ` +
        `not a pass, got ${result.status} (${combined(result)})`,
    );
    assert(
      combined(result).includes(bogus) || combined(result).toLowerCase().includes("docs"),
      `expected the violation to name the resolved directory, got:\n${combined(result)}`,
    );
  });

  // ==============================================================================================
  // 9. M7: a non-numeric budget argument -> exit 1 (a NaN comparison is always
  //    false, so a typo'd/misconfigured budget flag must never silently disable the budget check
  //    entirely rather than reporting the misconfiguration).
  // ==============================================================================================
  await check(
    "9. a non-numeric --max-still-bytes -> exit 1 (never a silently-disabled budget check)",
    async () => {
      const root = freshRoot();
      try {
        const big = path.join(root, "docs", "images", "oversized-still.png");
        writeSized(big, 500 * 1024);
        const result = runCli(["--root", root, "--max-still-bytes", "not-a-number"]);
        assert(
          result.status === 1,
          `expected exit 1 for a non-numeric budget argument (NaN comparisons are always false, ` +
            `so this must never silently pass), got ${result.status} (${combined(result)})`,
        );
        assert(
          /not-a-number|nan/i.test(combined(result)),
          `expected the violation to name the bad argument, got:\n${combined(result)}`,
        );
      } finally {
        cleanup(root);
      }
    },
  );

  // ==============================================================================================
  // 10. the README outside docs/
  // ==============================================================================================
  // `FEATURES.md` and `deploy/README.md` are manifest sources (docs-site/content.manifest.json), and
  // `README.md` was rewritten by this program and carries six image references. All three sat
  // outside the `docs/**` walk, so the reviewer's probe — appending
  // `![](docs/images/demo/nonexistent-file.png)` to README.md — passed at exit 0.
  for (const [n, rel] of [
    [10, "README.md"],
  ])
    await check(`${n}. an empty alt AND a dangling target in ${rel} -> exit 1 naming the file`, async () => {
      const root = freshRoot();
      try {
        mkdirSync(path.dirname(path.join(root, rel)), { recursive: true });
        writeFileSync(
          path.join(root, rel),
          `# outside docs\n\n![](docs/images/demo/nonexistent-file.png)\n`,
          "utf8",
        );
        const result = runCli(["--root", root]);
        assert(
          result.status === 1,
          `expected exit 1 — ${rel} is published but was outside the walk, got ${result.status}:\n${combined(result)}`,
        );
        const out = combined(result);
        assert(out.includes(rel), `expected the violation to name ${rel}, got:\n${out}`);
        assert(out.includes("empty alt"), `expected the empty-alt violation, got:\n${out}`);
        assert(out.includes("does not exist"), `expected the dangling-target violation, got:\n${out}`);
      } finally {
        cleanup(root);
      }
    });

  // ==============================================================================================
  // 14/15. an HTML <img> is a reference too (README.md's sized wordmark PNG is one). Empty alt and a
  // dangling src are violations exactly as for ![alt](src); a resolvable, alt-bearing tag is clean.
  // ==============================================================================================
  await check("14. an HTML <img> with empty alt and a dangling src -> exit 1 naming both violations", async () => {
    const root = freshRoot();
    try {
      const doc = path.join(root, "docs", "guide.md");
      appendFileSync(doc, '\n<p><img width="296" src="images/does-not-exist.png" alt=""></p>\n', "utf8");
      const result = runCli(["--root", root]);
      assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
      const out = combined(result);
      assert(/guide\.md:\d+/.test(out), `expected a file:line, got:\n${out}`);
      assert(out.includes("empty alt"), `expected the empty-alt violation, got:\n${out}`);
      assert(out.includes("does-not-exist.png"), `expected the missing target named, got:\n${out}`);
    } finally {
      cleanup(root);
    }
  });
  await check("15. an HTML <img> with alt text and a resolvable src (attributes in any order) -> exit 0", async () => {
    const root = freshRoot();
    try {
      const doc = path.join(root, "docs", "guide.md");
      appendFileSync(doc, "\n<img alt='the ok image' width=\"10\" src='images/ok.png'>\n", "utf8");
      const result = runCli(["--root", root]);
      assert(result.status === 0, `expected exit 0, got ${result.status} (${combined(result)})`);
    } finally {
      cleanup(root);
    }
  });

  // The negative control: these three are OPTIONAL. A tree with none of them (the base fixture) must
  // stay green, or the guard would fail every checkout that is not this repository.
  await check("13. a root with no README.md outside docs -> exit 0 (they are optional)", async () => {
    const root = freshRoot();
    try {
      const result = runCli(["--root", root]);
      assert(result.status === 0, `expected exit 0 on the clean base fixture, got ${result.status}:\n${combined(result)}`);
    } finally {
      cleanup(root);
    }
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
