#!/usr/bin/env node
// rehype-base-links.selftest.mjs — self-tests for docs-site/src/plugins/rehype-base-links.mjs,
// the build step that prefixes root-absolute internal URLs with the site's base path.
//
//   node docs-site/scripts/rehype-base-links.selftest.mjs
//
// ------------------------------------------------------------------------------------------
// WHY THIS FILE EXISTS 
// ------------------------------------------------------------------------------------------
// The plugin's header promised "only `href`/`src` values that start with a single `/`" while its
// walk reached exactly three shapes: a[href], img[src], source[src]. `link[href]`, `video[src]`,
// `poster` and `srcset` were all silently untouched — so on a project-page deployment
// (DOCS_BASE=/restactd) any of those would 404 with no guard to catch it, and the header would
// still read as if they were covered. The review's ruling left the choice open: narrow the header,
// or widen the walk. The walk was widened, because the header's claim is the honest general rule
// and the narrow version leaves a trap that fires the first time a synced doc grows a <video>.
//
// It is tested here rather than in the plugin file because the plugin had NO test of any kind: it
// ran only as part of a ~4-minute `make site-check`, where a wrong prefix shows up as a 404 in a
// link check, if at all. These cases run in milliseconds against hand-built hast trees.
//
// ------------------------------------------------------------------------------------------
// THE DECLARED CASE COUNT
// ------------------------------------------------------------------------------------------
// EXPECTED_CASES is asserted in BOTH directions at the end of the run — a case that stops running
// is as loud as one that appears. Cases: the three shapes that always worked (a/img/source), the
// four later additions (link[href], video[src]/[poster], audio[src], srcset on img and source), the
// five values that must NEVER be prefixed (protocol-relative, absolute, fragment, mailto,
// relative), the double-prefix guard, the base==='/' no-op, and a non-string property.
export const EXPECTED_CASES = 14;

import rehypeBaseLinks from "../src/plugins/rehype-base-links.mjs";

const BASE = "/restactd";

function el(tagName, properties, children = []) {
  return { type: "element", tagName, properties, children };
}

function root(...children) {
  return { type: "root", children };
}

function run(tree, base = BASE) {
  rehypeBaseLinks({ base })(tree);
  return tree;
}

function assert(cond, message) {
  if (!cond) throw new Error(message);
}

const failures = [];
let total = 0;

function check(name, fn) {
  total += 1;
  try {
    fn();
  } catch (err) {
    failures.push(`${name}: ${err.message}`);
  }
}

// ------------------------------------------------------------------------------------------
// The three shapes that worked first
// ------------------------------------------------------------------------------------------
check("1. a[href] is prefixed", () => {
  const node = el("a", { href: "/architecture/planes" });
  run(root(node));
  assert(node.properties.href === "/restactd/architecture/planes", `got ${node.properties.href}`);
});

check("2. img[src] is prefixed", () => {
  const node = el("img", { src: "/images/demo/nav.png" });
  run(root(node));
  assert(node.properties.src === "/restactd/images/demo/nav.png", `got ${node.properties.src}`);
});

check("3. source[src] is prefixed", () => {
  const node = el("source", { src: "/images/demo/nav.webm" });
  run(root(node));
  assert(node.properties.src === "/restactd/images/demo/nav.webm", `got ${node.properties.src}`);
});

// ------------------------------------------------------------------------------------------
// The four shapes the header claimed but the walk never reached
// ------------------------------------------------------------------------------------------
check("4. link[href] is prefixed (a stylesheet or canonical URL in synced content)", () => {
  const node = el("link", { rel: ["stylesheet"], href: "/styles/extra.css" });
  run(root(node));
  assert(node.properties.href === "/restactd/styles/extra.css", `got ${node.properties.href}`);
});

check("5. video[src] and video[poster] are both prefixed", () => {
  const node = el("video", { src: "/images/demo/tour.mp4", poster: "/images/demo/tour.png" });
  run(root(node));
  assert(node.properties.src === "/restactd/images/demo/tour.mp4", `src: ${node.properties.src}`);
  assert(
    node.properties.poster === "/restactd/images/demo/tour.png",
    `poster: ${node.properties.poster}`,
  );
});

check("6. audio[src] is prefixed (the same shape as video)", () => {
  const node = el("audio", { src: "/images/demo/clip.ogg" });
  run(root(node));
  assert(node.properties.src === "/restactd/images/demo/clip.ogg", `got ${node.properties.src}`);
});

check("7. srcset prefixes EVERY candidate and keeps its descriptors", () => {
  const node = el("img", { src: "/a.png", srcSet: "/a.png 1x, /a@2x.png 2x" });
  run(root(node));
  assert(
    node.properties.srcSet === "/restactd/a.png 1x, /restactd/a@2x.png 2x",
    `got ${node.properties.srcSet}`,
  );
});

check("8. srcset on <source> leaves non-root candidates alone", () => {
  const node = el("source", { srcSet: "https://cdn.example/a.png 1x, /a@2x.png 2x, b.png 3x" });
  run(root(node));
  assert(
    node.properties.srcSet === "https://cdn.example/a.png 1x, /restactd/a@2x.png 2x, b.png 3x",
    `got ${node.properties.srcSet}`,
  );
});

// ------------------------------------------------------------------------------------------
// The values that must never be prefixed — the header's own promise, one case per shape
// ------------------------------------------------------------------------------------------
check("9. a protocol-relative //host/x is left alone", () => {
  const node = el("a", { href: "//example.com/x" });
  run(root(node));
  assert(node.properties.href === "//example.com/x", `got ${node.properties.href}`);
});

check("10. an absolute URL, a fragment, a mailto: and a relative path are all left alone", () => {
  const nodes = [
    el("a", { href: "https://example.com/x" }),
    el("a", { href: "#a-heading" }),
    el("a", { href: "mailto:someone@example.com" }),
    el("a", { href: "../reference/faq" }),
  ];
  run(root(...nodes));
  const got = nodes.map((n) => n.properties.href);
  assert(
    JSON.stringify(got) ===
      JSON.stringify([
        "https://example.com/x",
        "#a-heading",
        "mailto:someone@example.com",
        "../reference/faq",
      ]),
    `got ${JSON.stringify(got)}`,
  );
});

check("11. a value already carrying the base is not prefixed twice", () => {
  const nodes = [el("a", { href: "/restactd" }), el("a", { href: "/restactd/guides/tour" })];
  run(root(...nodes));
  assert(nodes[0].properties.href === "/restactd", `got ${nodes[0].properties.href}`);
  assert(
    nodes[1].properties.href === "/restactd/guides/tour",
    `got ${nodes[1].properties.href}`,
  );
});

check("12. a srcset candidate already carrying the base is not prefixed twice", () => {
  const node = el("img", { srcSet: "/restactd/a.png 1x, /a@2x.png 2x" });
  run(root(node));
  assert(
    node.properties.srcSet === "/restactd/a.png 1x, /restactd/a@2x.png 2x",
    `got ${node.properties.srcSet}`,
  );
});

check("13. base '/' (root-served) is a complete no-op", () => {
  const node = el("a", { href: "/architecture/planes" });
  run(root(node), "/");
  assert(node.properties.href === "/architecture/planes", `got ${node.properties.href}`);
});

check("14. a non-string property is ignored, never coerced", () => {
  const node = el("a", { href: ["/a", "/b"] });
  run(root(node));
  assert(Array.isArray(node.properties.href), `href stopped being an array: ${node.properties.href}`);
});

// ------------------------------------------------------------------------------------------
if (total !== EXPECTED_CASES) {
  failures.push(
    `CASE COUNT: ran ${total} case(s), EXPECTED_CASES declares ${EXPECTED_CASES}. Move the ` +
      `constant in the same change that adds or removes a case — a silent shrink is exactly how ` +
      `a guard stops guarding.`,
  );
}

if (failures.length > 0) {
  console.error(`self-test: ${failures.length}/${total} case(s) FAILED`);
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log(`self-test: ${total}/${total} case(s) passed`);
