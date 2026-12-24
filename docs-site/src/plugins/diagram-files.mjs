/* diagram-files — writes every diagram on the built site out as a standalone, full-size SVG.
 *
 * `rehype-diagram-figure.mjs` wraps each drawing in `<figure data-diagram-file="<hash>.svg">` and
 * links the drawing to `/<DIAGRAM_DIR>/<hash>.svg`. This integration makes that link resolve: after
 * Astro has generated the pages, it reads each built page that carries a diagram, lifts the `<svg>`
 * out of the figure, and writes it to `dist/<DIAGRAM_DIR>/<hash>.svg`.
 *
 * WHY FROM THE BUILT HTML, NOT FROM THE REHYPE PLUGIN. Astro's content layer can serve a page's
 * rendered HTML from its cache without re-running the markdown pipeline, so a file written by the
 * rehype plugin would silently go missing on a cached build. (Today starlight-links-validator
 * clears that cache at the start of every build, so the case does not arise — but that is another
 * plugin's behaviour, not a guarantee.) The built page always carries the figure, cached or not, so
 * reading it back is the one source that cannot disagree with the link.
 *
 * IT PARSES MARKUP, which no other site-authored step does — but only pages this site's own build or
 * dev server produced, never anything a viewer's browser runs (docs-site/README.md, "Diagrams").
 *
 * WHY `astro:build:generated`. starlight-links-validator checks every link — these included — in
 * ITS `astro:build:done` hook, against the files in the output directory. `build:generated` runs
 * before any `build:done`, so the files exist by the time a missing one would be reported.
 *
 * WHAT CHANGES ON THE WAY OUT. A standalone SVG is parsed as XML, not HTML, so it is serialised with
 * every empty element self-closed, under an XML declaration. Two options do that, one per space:
 * `closeEmptyElements` in SVG space, and `closeSelfClosing` inside a `<foreignObject>`, `<desc>`
 * or `<title>`, which hast-util-to-html (since 9.0.6) serialises as HTML, as the HTML spec's
 * integration points are. Without the second, a raw void element there, such as a `<br>`, stays
 * unclosed and the file is unparseable (#897). (rehype-diagram-figure already turns a mermaid
 * label's `<br>` into a span, so this guards what a future label might carry.) Mermaid sizes the inline copy to its column
 * (`width="100%"`, `style="max-width: …"`); the standalone copy takes its natural size from its
 * `viewBox` instead, which is what "full size" means for a vector the reader can then zoom. Nothing
 * else is touched: the drawing's own corrections and backdrop already travel inside the `<svg>`.
 *
 * IN `astro dev` the build hook does not run, so a dev-only middleware answers the same URLs: it takes
 * the page named by the request's Referer (path and query only, http or https), fetches that page
 * from the dev server's own bound address with a short timeout, and lifts the file out of it with
 * the function above. A request with no usable Referer gets a plain-text 404 naming
 * `make docs-site-preview`.
 */

import { mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { fromHtml } from 'hast-util-from-html';
import { toHtml } from 'hast-util-to-html';
import { DIAGRAM_DIR } from './rehype-diagram-figure.mjs';

const NAME_RE = /^[0-9a-f]{16}\.svg$/;

/** @param {any} node @param {(n: any) => boolean} test @returns {any} */
const find = (node, test) => {
  if (test(node)) return node;
  for (const child of node.children ?? []) {
    const hit = find(child, test);
    if (hit) return hit;
  }
  return undefined;
};

/** @param {any} node @param {(n: any) => boolean} test @param {any[]} out */
const findAll = (node, test, out = []) => {
  if (test(node)) out.push(node);
  else for (const child of node.children ?? []) findAll(child, test, out);
  return out;
};

/**
 * Every diagram file a built page asks for, as `[name, xml]` pairs.
 * @param {string} html
 * @returns {Array<[string, string]>}
 */
export function diagramFilesFromHtml(html) {
  const tree = fromHtml(html);
  /** @type {Array<[string, string]>} */
  const files = [];
  const figures = findAll(
    tree,
    (n) => n.type === 'element' && n.tagName === 'figure' && n.properties?.dataDiagramFile,
  );
  for (const figure of figures) {
    const name = String(figure.properties.dataDiagramFile);
    // The name becomes a path under dist/. It is this site's own hash, but a page is parsed back
    // here, so it is checked rather than trusted: no separator, no `..`, nothing but the hash.
    if (!NAME_RE.test(name)) throw new Error(`diagram-files: refusing file name ${JSON.stringify(name)}`);
    const svg = find(figure, (n) => n.type === 'element' && n.tagName === 'svg');
    if (!svg) throw new Error(`diagram-files: figure ${name} has no <svg>`);
    files.push([name, standalone(svg)]);
  }
  return files;
}

/** @param {any} svg @returns {string} */
function standalone(svg) {
  const properties = { ...svg.properties };
  const box = String(properties.viewBox ?? '').trim().split(/[\s,]+/).map(Number);
  if (box.length === 4 && box.every(Number.isFinite)) {
    properties.width = box[2];
    properties.height = box[3];
    delete properties.style;
  }
  properties.xmlns = 'http://www.w3.org/2000/svg';
  const body = toHtml(
    { ...svg, properties },
    { space: 'svg', closeEmptyElements: true, closeSelfClosing: true },
  );
  return `<?xml version="1.0" encoding="UTF-8"?>\n${body}\n`;
}

/** @param {string} dir @returns {string[]} */
const htmlFiles = (dir) =>
  readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((d) => d.isFile() && d.name.endsWith('.html'))
    .map((d) => path.join(d.parentPath, d.name));

/**
 * The dev server's answer to a diagram URL. `address()` is the dev server's own origin
 * (`http://127.0.0.1:4321`, or '' before it listens); `fetchImpl` is only swapped by the self-test.
 * @param {string} base
 * @param {() => string} address
 * @param {{ fetchImpl?: typeof fetch, timeoutMs?: number, maxBytes?: number }} [opts]
 * @returns {(req: any, res: any, next: () => void) => void}
 */
export const devMiddleware = (base, address, opts = {}) => {
  const { fetchImpl = fetch, timeoutMs = 5000, maxBytes = 16 * 1024 * 1024 } = opts;
  return (req, res, next) => {
    // Vite may or may not have stripped the base from the URL by the time a setup middleware sees it.
    const tail = `/${DIAGRAM_DIR}/`;
    const url = String(req.url ?? '').split('?')[0];
    if (!url.startsWith(tail) && !url.startsWith(base.replace(/\/$/, '') + tail)) return next();
    const name = url.slice(url.lastIndexOf('/') + 1);
    const fail = (/** @type {string} */ why) => {
      res.statusCode = 404;
      res.setHeader('content-type', 'text/plain; charset=utf-8');
      res.end(`${why}\nThe full-size diagram files are written by a build. Run \`make docs-site-preview\` to see them.\n`);
    };
    if (!NAME_RE.test(name)) return fail('Not a diagram file name.');
    const origin = address();
    if (!origin) return fail('The dev server has no address yet.');
    /** @type {URL} */
    let page;
    try {
      const ref = new URL(String(req.headers.referer ?? ''));
      if (ref.protocol !== 'http:' && ref.protocol !== 'https:') throw new Error('scheme');
      // Only the Referer's path and query are kept; the host always comes from the server itself.
      page = new URL(`${ref.pathname}${ref.search}`, origin);
      if (page.origin !== new URL(origin).origin) throw new Error('origin');
    } catch {
      return fail('No page to read this diagram from.');
    }
    const gone = new AbortController();
    res.on?.('close', () => {
      if (!res.writableEnded) gone.abort();
    });
    const signal = AbortSignal.any([AbortSignal.timeout(timeoutMs), gone.signal]);
    fetchImpl(page, { signal })
      .then(async (r) => {
        if (!r.ok) return '';
        // Read as a stream and stop at the cap, so a chunked body is bounded too.
        const reader = r.body?.getReader();
        if (!reader) return '';
        const chunks = [];
        let size = 0;
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          size += value.length;
          if (size > maxBytes) {
            await reader.cancel();
            return '';
          }
          chunks.push(value);
        }
        return Buffer.concat(chunks).toString('utf8');
      })
      .then((html) => {
        const hit = html ? diagramFilesFromHtml(html).find(([n]) => n === name) : undefined;
        if (!hit) return fail('The page that linked here does not carry this diagram.');
        res.statusCode = 200;
        res.setHeader('content-type', 'image/svg+xml');
        res.end(hit[1]);
      })
      .catch(() => {
        if (!gone.signal.aborted) fail('Could not read the page that linked here.');
      });
  };
};

/** @returns {import('astro').AstroIntegration} */
export default function diagramFiles() {
  let base = '/';
  return {
    name: 'restactd:diagram-files',
    hooks: {
      'astro:config:setup': ({ config }) => {
        base = config.base;
      },
      'astro:server:setup': ({ server }) => {
        server.middlewares.use(
          devMiddleware(base, () => {
            const a = server.httpServer?.address();
            if (!a || typeof a !== 'object') return '';
            // A wildcard bind is reached through its loopback; an IPv6 literal needs brackets.
            const host = a.address === '::' ? '::1' : a.address === '0.0.0.0' ? '127.0.0.1' : a.address;
            return `http://${host.includes(':') ? `[${host}]` : host}:${a.port}`;
          }),
        );
      },
      'astro:build:generated': ({ dir, logger }) => {
        const root = fileURLToPath(dir);
        const out = path.join(root, DIAGRAM_DIR);
        mkdirSync(out, { recursive: true });
        /** @type {Set<string>} */
        const written = new Set();
        for (const file of htmlFiles(root)) {
          const html = readFileSync(file, 'utf8');
          if (!html.includes('data-diagram-file')) continue;
          for (const [name, xml] of diagramFilesFromHtml(html)) {
            if (written.has(name)) continue;
            writeFileSync(path.join(out, name), xml);
            written.add(name);
          }
        }
        logger.info(`wrote ${written.size} full-size diagram file(s) to ${DIAGRAM_DIR}/`);
      },
    },
  };
}
