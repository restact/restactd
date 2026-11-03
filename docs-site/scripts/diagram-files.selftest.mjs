#!/usr/bin/env node
// diagram-files.selftest.mjs — self-tests for docs-site/src/plugins/rehype-diagram-figure.mjs and
// docs-site/src/plugins/diagram-files.mjs: the figure each diagram is put on, and the standalone
// full-size SVG file written from it.
//
//   node docs-site/scripts/diagram-files.selftest.mjs
//
// ------------------------------------------------------------------------------------------
// WHY THIS FILE EXISTS (2026-10-06)
// ------------------------------------------------------------------------------------------
// The System Context diagram's "Model calls" edge label rendered as a row of dots on the published
// site: Starlight's prose spacing (`* + * { margin-top: 1rem }`) reached into mermaid's HTML labels
// and pushed the text out of a `<foreignObject>` sized without it. The fix is one class
// (`not-content`) on the figure, and a class that silently goes missing brings the bug back with
// nothing to say so — case 1 pins it. The same change made every diagram a link to its own
// full-size SVG file; the file is parsed as XML, where one unclosed mermaid `<br>` makes it
// unopenable, so the serialisation is pinned here too rather than only by eye in a browser.
//
// These run in milliseconds against hand-built hast trees; the real build is `make docs-site-check`.
//
// ------------------------------------------------------------------------------------------
// THE DECLARED CASE COUNT
// ------------------------------------------------------------------------------------------
// EXPECTED_CASES is asserted in BOTH directions at the end of the run — a case that stops running
// is as loud as one that appears.
export const EXPECTED_CASES = 13;

import { fromHtml } from "hast-util-from-html";
import { toHtml } from "hast-util-to-html";
import rehypeDiagramFigure, { DIAGRAM_DIR } from "../src/plugins/rehype-diagram-figure.mjs";
import { diagramFilesFromHtml } from "../src/plugins/diagram-files.mjs";

const PLATE = "#0b1114"; // --c4-plate in theme.css

function el(tagName, properties, children = []) {
  return { type: "element", tagName, properties, children };
}

/** What rehype-mermaid leaves behind: a bare <svg> with an HTML label holding a <br>. */
function mermaidSvg(id = "mermaid-0", label = "Model calls") {
  return el(
    "svg",
    {
      id,
      ariaRoleDescription: "flowchart-v2",
      viewBox: "-8 -8 900 500",
      width: "100%",
      style: "max-width: 900px;",
      xmlns: "http://www.w3.org/2000/svg",
    },
    [
      el("g", { className: ["edgeLabel"] }, [
        el("foreignObject", { width: 88, height: 24 }, [
          el("div", { xmlns: "http://www.w3.org/1999/xhtml" }, [
            el("div", {}, [{ type: "text", value: label }]),
            el("br", {}),
            el("div", {}, [{ type: "text", value: "a & b" }]),
          ]),
        ]),
      ]),
    ],
  );
}

function render(children, path = "/x/src/content/docs/docs/architecture/c4-context.md") {
  const tree = { type: "root", children };
  rehypeDiagramFigure({ plate: PLATE })(tree, { path });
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

check("1. the figure opts out of Starlight's prose spacing (not-content)", () => {
  const [figure] = render([mermaidSvg()]).children;
  assert(figure.tagName === "figure", `got <${figure.tagName}>`);
  const cls = figure.properties.className;
  assert(cls.includes("ta-diagram") && cls.includes("not-content"), `className ${JSON.stringify(cls)}`);
});

check("13. a wide drawing fits the column: the canvas carries no inline min-width", () => {
  const wide = mermaidSvg();
  wide.properties.viewBox = "0 0 3668 1200";
  wide.children.push(el("div", { style: "font-size: 70%; margin-top: 0px" }));
  const [fig] = render([wide]).children;
  const canvas = fig.children[0];
  assert(!/min-width/.test(String(canvas.properties.style ?? "")), `got ${canvas.properties.style}`);
});

check("2. a click on the drawing opens its file — through an overlay, never a wrapping link", () => {
  const [figure] = render([mermaidSvg()]).children;
  const name = figure.properties.dataDiagramFile;
  assert(/^[0-9a-f]{16}\.svg$/.test(name), `data-diagram-file ${name}`);
  const [canvas] = figure.children;
  const [svg, zoom] = canvas.children;
  // The labels stay readable to a screen reader only while no link wraps them.
  assert(canvas.tagName === "div" && svg.tagName === "svg", `canvas holds <${svg?.tagName}>`);
  assert(zoom.tagName === "a" && zoom.properties.href === `/${DIAGRAM_DIR}/${name}`, `href ${zoom.properties.href}`);
  assert(zoom.children.length === 0, "the overlay wraps content");
  assert(zoom.properties.ariaHidden === "true" && zoom.properties.tabIndex === -1, "the overlay is reachable by AT or Tab");
});

check("3. the actions offer open and download, the download named after the page", () => {
  const [figure] = render([mermaidSvg(), mermaidSvg("mermaid-1", "Other")]).children;
  const actions = figure.children[1];
  // Not a <figcaption>: that would name the figure "Open full size Download SVG".
  assert(actions.tagName === "div", `got <${actions?.tagName}>`);
  const [open, download] = actions.children;
  assert(open.properties.target === "_blank", "open is not a new tab");
  assert(open.children.some((c) => c.properties?.className?.includes("sr-only")), "the new tab is not announced");
  assert(download.properties.download === "restactd-c4-context.svg", `download ${download.properties.download}`);
});

check("4. a second diagram on one page gets a numbered download name", () => {
  const tree = render([mermaidSvg(), mermaidSvg("mermaid-1", "Other")]);
  const download = tree.children[1].children[1].children[1];
  assert(download.properties.download === "restactd-c4-context-2.svg", `download ${download.properties.download}`);
});

check("5. the svg carries its own scoped corrections and a backdrop", () => {
  const [figure] = render([mermaidSvg()]).children;
  const svg = figure.children[0].children[0];
  const style = svg.children.find((n) => n.tagName === "style");
  assert(style, "no <style> in the svg");
  const css = style.children[0].value;
  for (const rule of ["#mermaid-0 g.cluster > rect", "fill-opacity: 0", "stroke-opacity: 0", ".flowchart-link"]) {
    assert(css.includes(rule), `css lacks ${rule}`);
  }
  const rect = svg.children.find((n) => n.tagName === "rect");
  assert(rect && rect.properties.fill === PLATE, "no plate backdrop");
  assert(rect.properties.x === -8 && rect.properties.width === 900, `backdrop geometry ${JSON.stringify(rect.properties)}`);
});

check("6. an svg mermaid did not draw is left alone", () => {
  const icon = el("svg", { viewBox: "0 0 24 24" });
  const [out] = render([icon]).children;
  assert(out === icon && out.children.length === 0, "a non-diagram svg was wrapped or dressed");
});

check("7. the standalone file is XML: declaration, xmlns, every void element closed", () => {
  // Raw void elements straight into the page, not through the plugin (which removes a label's
  // <br> — case 10), so this pins the serialiser's own closing of any void element a future label
  // carries. foreignObject, title and desc are HTML integration points, which hast-util-to-html
  // serialises as HTML since 9.0.6 (#897).
  const html =
    '<figure data-diagram-file="0123456789abcdef.svg"><svg viewBox="0 0 10 10">' +
    "<title>a<br>b</title><desc>c<wbr>d</desc>" +
    '<foreignObject><div xmlns="http://www.w3.org/1999/xhtml">a<br>b &amp; c<hr><img src="x.png" alt=""><wbr></div></foreignObject>' +
    "</svg></figure>";
  const files = diagramFilesFromHtml(html);
  assert(files.length === 1, `got ${files.length} file(s)`);
  const [, xml] = files[0];
  assert(xml.startsWith('<?xml version="1.0" encoding="UTF-8"?>\n<svg'), xml.slice(0, 60));
  assert(xml.includes('xmlns="http://www.w3.org/2000/svg"'), "no svg xmlns");
  for (const tag of ["br", "hr", "img", "wbr"]) {
    assert(xml.includes(`<${tag}`), `the <${tag}> under test is missing`);
    assert(!new RegExp(`<${tag}(\\s[^>]*)?(?<!\\/)>`).test(xml), `an unclosed <${tag}> survived`);
  }
  assert(!/&(?!#x?[0-9a-fA-F]+;|amp;|lt;|gt;|quot;|apos;)/.test(xml), "a non-XML entity survived");
});

check("8. the standalone file takes its natural size from the viewBox", () => {
  const html = toHtml({ type: "root", children: render([mermaidSvg()]).children });
  const [, xml] = diagramFilesFromHtml(html)[0];
  // On the <svg> tag itself — the backdrop <rect> carries the same numbers, so a check on the
  // whole file passes with the sizing deleted (found by mutation, 2026-10-06 review).
  const open = xml.match(/<svg[^>]*>/)?.[0] ?? "";
  assert(/ width="900"/.test(open) && / height="500"/.test(open), open);
  assert(!xml.includes("max-width"), "the column-fitting max-width survived");
});

check("9. a figure naming anything but a hash is refused", () => {
  const html = '<figure data-diagram-file="../../etc/x.svg"><svg viewBox="0 0 1 1"></svg></figure>';
  let threw = false;
  try {
    diagramFilesFromHtml(html);
  } catch {
    threw = true;
  }
  assert(threw, "a traversal name was accepted");
});

check("10. a label line break survives the page round trip as ONE break", () => {
  // Astro stringifies with hast-util-to-html's defaults; a browser then parses the page as HTML.
  const page = toHtml({ type: "root", children: render([mermaidSvg()]).children });
  assert(!page.includes("<br"), `a <br> reached the page: ${page.match(/<br[^>]*>(<\/br>)?/)?.[0]}`);
  const reparsed = fromHtml(page);
  const breaks = [];
  const walk = (n) => {
    if (n.tagName === "br" || (n.tagName === "span" && n.properties?.style === "display: block")) breaks.push(n);
    (n.children ?? []).forEach(walk);
  };
  walk(reparsed);
  assert(breaks.length === 1, `one source break became ${breaks.length}`);
});

check("11. one drawing on two pages is one file, whatever mermaid numbered it", () => {
  const a = render([mermaidSvg("mermaid-0")]).children[0].properties.dataDiagramFile;
  const b = render([mermaidSvg("mermaid-3")], "/x/c4-all-views.md").children[0].properties.dataDiagramFile;
  const c = render([mermaidSvg("mermaid-0", "Different")]).children[0].properties.dataDiagramFile;
  assert(a === b, `same drawing hashed apart: ${a} vs ${b}`);
  assert(a !== c, "different drawings share a file");
});

check("12. a drawing with no usable id stops the build", () => {
  for (const id of [null, "1abc", "x;}body{display:none"]) {
    let threw = false;
    try {
      render([mermaidSvg(id)]);
    } catch {
      threw = true;
    }
    assert(threw, `id ${JSON.stringify(id)} was accepted`);
  }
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
