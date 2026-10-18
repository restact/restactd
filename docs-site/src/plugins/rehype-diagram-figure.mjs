/* rehype-diagram-figure — puts each build-time-rendered diagram on a plate, and links it to its
 * own full-size vector file.
 *
 * rehype-mermaid replaces a ```mermaid fence with a bare <svg>. A bare <svg> is awkward to style:
 * it is the drawing, so it cannot also be the frame — padding around the drawing, a hairline, a
 * radius, and a scroll container for a diagram wider than the column all belong to something
 * else. This wraps it in one <figure> so theme.css (the `.ta-diagram` rules) has an element to dress.
 *
 * THE FIGURE IS `not-content`, and the diagram is unreadable without it. Starlight spaces prose
 * with `.sl-markdown-content :not(…) + :not(…) { margin-top: 1rem }`, and a mermaid label is
 * prose-shaped HTML — `<div>`s and `<p>`s inside a `<foreignObject>` — so that rule reached into
 * every label and pushed its text down by 16px. The `<foreignObject>` was sized by mermaid at
 * build time WITHOUT that margin, so the text overflowed it and was clipped: a one-line edge label
 * ("Model calls", 24px tall) showed only the bottoms of its letters, and every node description
 * lost its last line. `.not-content` is Starlight's own documented opt-out from those rules
 * (`:where(.not-content *)`), so the labels lay out exactly as mermaid measured them.
 *
 * For the same symptom there was a second cause: each label `<br>` reached the page doubled, adding
 * a line nobody measured. `unbreak` below carries that one.
 *
 * THE FULL-SIZE FILE. A column-width inline diagram is too small to read once it has more than a
 * handful of boxes, so each one links to the same SVG as a standalone file: two actions under the
 * drawing (open it, download it), and a click anywhere on the drawing opens it too. The file is
 * written after the build by `diagram-files.mjs` from the HTML this plugin produced — not here,
 * because Astro's content layer can serve a page's rendered HTML from its cache without running
 * this plugin at all, and a file written here would then be missing. This plugin only names the
 * file (`data-diagram-file`, a content hash, so the same drawing on two pages is one file) and
 * links to it; the links are root-absolute, and `rehype-base-links` (registered after this) adds
 * the deployment's base.
 *
 * THE DRAWING IS NOT INSIDE A LINK. Its labels are real text a screen reader can walk, and a link
 * wrapped round them would be read by its own name instead, hiding all of it. So the click target
 * is a separate, EMPTY overlay anchor laid over the drawing (theme.css (the `.ta-diagram` rules)), `aria-hidden` and out of
 * the tab order: a mouse convenience only. The two actions under the drawing are the keyboard and
 * screen-reader path, and they sit in a plain `<div>`, not a `<figcaption>`, because a caption
 * would name the figure "Open full size Download SVG".
 *
 * THE SVG CARRIES ITS OWN CORRECTIONS, so the standalone file looks like the inline one. They used
 * to live in theme.css (the `.ta-diagram` rules), where a standalone copy could not see them; a `<style>` scoped to the
 * drawing's own id and a backdrop `<rect>` now travel inside the `<svg>` (see `ownStyles` below).
 *
 * It builds hast nodes — tag names and property objects — and moves the already-parsed <svg> into
 * them as a child. No string is parsed as markup; the one text node it creates is CSS.
 *
 * Must be registered AFTER rehype-mermaid (it looks for what that plugin left behind) and BEFORE
 * rehype-base-links (which prefixes the links this one writes).
 */

import { createHash } from 'node:crypto';
import path from 'node:path';

/** Where the standalone files are served, relative to the site's base. One home: diagram-files.mjs
 *  imports it to decide where to write. */
export const DIAGRAM_DIR = 'diagrams';

/* The corrections every exported diagram needs, scoped to one drawing by its id.

   THE TWO RECTS THE DSL CANNOT REACH. The element styles in the generated DSL (from the `--c4-*` tokens in theme.css) colour every node, but
   Structurizr's Mermaid exporter writes `fill:#ffffff` for the outer `diagram` subgraph and for
   every boundary subgraph with no style consulted at all — so without these rules the whole
   diagram sits on a white slab. `fill` itself is unwinnable: mermaid emits it inline with
   `!important`, and an inline `!important` beats any stylesheet's. `fill-opacity` is a SEPARATE
   property that the inline declaration never sets, which is why it lands where `fill` cannot.

   The outer wrapper additionally strokes itself white; it is the only cluster whose border is
   hidden, because the boundary rects' own stroke is the `--c4-element-line` colour and is worth keeping. Matching it
   by the exporter's own subgraph id (`…-diagram`, from `subgraph diagram [...]`) is deliberate: if a
   future exporter renames it, the diagram goes visibly wrong rather than quietly wrong. Re-check
   this on any mermaid or Structurizr bump.

   AND THE EDGES, which the exporter also paints white — `linkStyle default fill:#ffffff` becomes an
   inline `style="fill:#ffffff"` on every `<path class="flowchart-link">`. An edge is an OPEN curve,
   so a fill paints the region it implies: on the plate that is a white wash under half the diagram.
   Unlike the node directives this one carries NO `!important`, so an `!important` here beats it.

   The relationship plane itself (edge strokes, arrowheads, label ink and label plate) is mermaid's,
   set from theme tokens by `themeVariables` in `docs-site/astro.config.mjs` — nothing to correct here. */
const ownStyles = (id) =>
  [
    `#${id} g.cluster > rect { fill-opacity: 0; }`,
    `#${id} g.cluster[id$='-diagram'] > rect { stroke-opacity: 0; }`,
    `#${id} .flowchart-link { fill: none !important; }`,
  ].join('\n');

/** A stable name for a drawing: a hash of its tree with source positions dropped and its own id
 *  normalised, so moving a fence within a page does not rename its file, and one drawing on two
 *  pages is one file. Mermaid numbers its drawings per page (`mermaid-0`, `mermaid-1` …) and that id
 *  runs all through the svg — its `<style>`, its marker ids — so without the normalisation the C4
 *  gallery's copy of a view and the prose page's copy differ in nothing else yet hash apart. */
const contentName = (node, id) =>
  createHash('sha256')
    .update(
      JSON.stringify(node, (key, value) => (key === 'position' ? undefined : value))
        .split(id)
        .join('\u0000id'),
    )
    .digest('hex')
    .slice(0, 16);

/** `docs/architecture/c4-context.md` → `restactd-c4-context`. Only the saved file's name; the URL
 *  is the content hash. */
const downloadStem = (file) => {
  const from = typeof file?.path === 'string' ? path.basename(file.path).replace(/\.mdx?$/, '') : '';
  const slug = from.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');
  return slug ? `restactd-${slug}` : 'restactd-diagram';
};

const el = (tagName, properties, children = []) => ({ type: 'element', tagName, properties, children });
const text = (value) => ({ type: 'text', value });

/* A wide drawing must not be scaled down until its text is unreadable. Mermaid's labels are 16px at
   natural size and the type and technology lines are a percentage of that (70% is 11.2px). The
   smallest font in the drawing sets the scale below which it would drop under 10px, and the canvas
   takes that fraction of the viewBox width as a minimum; the figure (overflow-x: auto) scrolls
   sideways inside itself. */
const BASE_FONT_PX = 16;
const MIN_TEXT_PX = 10;
const smallestFontPx = (node) => {
  let smallest = BASE_FONT_PX;
  const scan = (n) => {
    const values = [];
    if (typeof n?.properties?.style === 'string') values.push(n.properties.style);
    if (n?.type === 'text' && typeof n.value === 'string') values.push(n.value);
    for (const v of values) {
      for (const m of v.matchAll(/font-size\s*:\s*([\d.]+)(%|px)/g)) {
        const px = m[2] === '%' ? (BASE_FONT_PX * Number(m[1])) / 100 : Number(m[1]);
        if (px > 0 && px < smallest) smallest = px;
      }
    }
    for (const c of n?.children ?? []) scan(c);
  };
  scan(node);
  return smallest;
};
const minCanvasWidth = (viewBoxWidth, node) =>
  Math.round(viewBoxWidth * Math.min(1, MIN_TEXT_PX / smallestFontPx(node)));

/* EVERY LABEL `<br>` BECOMES AN EMPTY BLOCK `<span>`, or each line break renders as two. Astro
   stringifies the page with hast-util-to-html, which switches to SVG rules at an `<svg>` and does
   not switch back inside a `<foreignObject>`; under SVG rules an empty element is written open and
   closed, so a label's `<br>` reaches the page as `<br></br>` — and an HTML parser reads `</br>` as
   a SECOND `<br>`. Every node description that wraps ("A person using the app in a / browser")
   then gained a blank line mermaid never measured, and its last line was clipped. Astro's
   stringify options are not configurable, so the fix is in the tree: an empty `display: block`
   span between two runs of inline text breaks the line exactly as a `<br>` does, and an empty
   span written as `<span …></span>` parses back as one element. */
const unbreak = (node) => {
  const children = node.children;
  if (!Array.isArray(children)) return;
  for (let i = 0; i < children.length; i++) {
    const child = children[i];
    if (child?.type !== 'element') continue;
    if (child.tagName === 'br') children[i] = el('span', { style: 'display: block' });
    else unbreak(child);
  }
};

/**
 * @param {{ plate?: string }} [options] `plate` paints a backdrop behind the drawing, so the
 *   standalone file is not transparent black-on-nothing in a viewer with a white page.
 * @returns {(tree: import('hast').Root, file?: { path?: string }) => void}
 */
export default function rehypeDiagramFigure(options = {}) {
  const plate = options.plate;
  return (tree, file) => {
    const stem = downloadStem(file);
    let count = 0;

    /** @param {any} svg */
    const dress = (svg) => {
      const id = svg.properties?.id;
      // The corrections are scoped by this id, so it is checked before it is written into CSS — and
      // a drawing that fails the check stops the build rather than shipping a white slab quietly.
      if (typeof id !== 'string' || !/^[A-Za-z][\w-]*$/.test(id)) {
        throw new Error(`rehype-diagram-figure: a mermaid svg has no usable id (${JSON.stringify(id)})`);
      }
      const own = [el('style', {}, [text(ownStyles(id))])];
      const box = String(svg.properties?.viewBox ?? '').trim().split(/[\s,]+/).map(Number);
      if (plate && box.length === 4 && box.every(Number.isFinite)) {
        const [x, y, width, height] = box;
        own.push(el('rect', { x, y, width, height, fill: plate, className: ['ta-diagram-backdrop'] }));
      }
      svg.children = [...own, ...(svg.children ?? [])];
      unbreak(svg);
    };

    /** @param {{ children?: any[] }} parent */
    const walk = (parent) => {
      const children = parent.children;
      if (!Array.isArray(children)) return;
      for (let i = 0; i < children.length; i++) {
        const node = children[i];
        if (node?.type !== 'element') continue;
        // `ariaRoleDescription` is hast's property name for `aria-roledescription`, which
        // mermaid stamps on every diagram it draws. Asides and social icons are also `svg` in this
        // tree and must not be wrapped, so the attribute — not the tag — is the test.
        if (node.tagName === 'svg' && node.properties?.ariaRoleDescription) {
          count += 1;
          dress(node);
          const name = `${contentName(node, node.properties.id)}.svg`;
          const href = `/${DIAGRAM_DIR}/${name}`;
          const vbw = String(node.properties?.viewBox ?? '').trim().split(/[\s,]+/).map(Number)[2];
          const canvasProps = { className: ['ta-diagram-canvas'] };
          if (Number.isFinite(vbw) && vbw > 0) canvasProps.style = `min-width: ${minCanvasWidth(vbw, node)}px`;
          const download = `${stem}${count > 1 ? `-${count}` : ''}.svg`;
          children[i] = el(
            'figure',
            { className: ['ta-diagram', 'not-content'], dataDiagramFile: name },
            [
              el('div', canvasProps, [
                node,
                el('a', {
                  href,
                  target: '_blank',
                  rel: ['noopener'],
                  className: ['ta-diagram-zoom'],
                  ariaHidden: 'true',
                  tabIndex: -1,
                }),
              ]),
              el('div', { className: ['ta-diagram-actions'] }, [
                el('a', { href, target: '_blank', rel: ['noopener'] }, [
                  text('Open full size'),
                  el('span', { className: ['sr-only'] }, [text(' (opens in a new tab)')]),
                ]),
                el('a', { href, download }, [text('Download SVG')]),
              ]),
            ],
          );
          continue;
        }
        walk(node);
      }
    };
    walk(tree);
  };
}
