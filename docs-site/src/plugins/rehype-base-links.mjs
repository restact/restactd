/* rehype-base-links — prefix root-absolute internal URLs with the site's base path.
 *
 * WHY. Astro base-prefixes the URLs IT owns — the favicon, asset chunks, the site title's href —
 * and nothing it does not. A hand-written `[three planes](/architecture/planes)` is emitted
 * verbatim, so on a project-repo Pages deployment (`DOCS_BASE=/restactd`) every such link 404s,
 * including the two recovery links on the 404 page itself.
 *
 * This has to be a build step rather than a rule for authors, because most of this site's prose is
 * SYNCED from `docs/` in the stackumi repository. Those files are written for a repository, not
 * for this base path, and nobody will hand-prefix them on the way in.
 *
 * WHAT IT TOUCHES. URL-valued attributes whose value starts with a single `/`, on the elements
 * listed in `URL_ATTRS` below: `a[href]`, `link[href]`, `img[src]`, `source[src]`, `video[src]`,
 * `video[poster]`, `audio[src]`, and `srcset` on `img`/`source`. A protocol-relative `//host/x`, an
 * absolute `https://…`, a fragment, a `mailto:` and an already-relative path are all left exactly
 * as they are, and a value already carrying the base is not prefixed twice.
 *
 * That element list is the whole contract, and it is enumerated in ONE place — the table below —
 * so the header cannot drift from the walk. It did: until M9 (the docs program's whole-branch
 * review) this paragraph said "only `href`/`src` values that start with a single `/`" while the
 * walk reached three shapes, so `link`, `video`, `poster` and `srcset` were silently untouched and
 * would 404 on a project-page deployment with nothing to catch it. Adding an element or attribute
 * means adding a row here and a case to `docs-site/scripts/rehype-base-links.selftest.mjs`.
 *
 * It rewrites an existing string property in place. It creates no element and parses no markup.
 */

// tagName -> the URL-valued attributes to prefix on it. hast property names, so `srcset` is
// `srcSet` (hast camel-cases HTML attribute names) — it is handled separately below because its
// value is a comma-separated candidate list, not a single URL.
const URL_ATTRS = {
  a: ['href'],
  link: ['href'],
  img: ['src'],
  source: ['src'],
  video: ['src', 'poster'],
  audio: ['src'],
};
const SRCSET_TAGS = new Set(['img', 'source']);

/**
 * @param {{ base?: string }} [options]
 * @returns {(tree: import('hast').Root) => void}
 */
export default function rehypeBaseLinks(options = {}) {
  const raw = options.base ?? '/';
  // '/' means root-served: nothing to prefix. Otherwise normalise to '/prefix' with no trailer.
  const base = raw === '/' ? '' : `/${raw.replace(/^\/+|\/+$/g, '')}`;

  return (tree) => {
    if (!base) return;

    const prefix = (node, attr) => {
      const value = node.properties?.[attr];
      if (typeof value !== 'string') return;
      if (!value.startsWith('/') || value.startsWith('//')) return;
      if (value === base || value.startsWith(`${base}/`)) return;
      node.properties[attr] = base + value;
    };

    // `srcset` is `url [descriptor], url [descriptor]` — split on commas, prefix each candidate's
    // URL part, re-join. Splitting and re-joining on the same separator is lossless for the pieces
    // it does not touch, and only a piece starting with a single `/` is ever touched, so a
    // comma-bearing `data:` URI passes through byte-identically.
    const prefixSrcSet = (node) => {
      const value = node.properties?.srcSet;
      if (typeof value !== 'string') return;
      node.properties.srcSet = value
        .split(',')
        .map((candidate) => {
          const match = /^(\s*)(\S+)(.*)$/.exec(candidate);
          if (!match) return candidate;
          const [, lead, url, rest] = match;
          if (!url.startsWith('/') || url.startsWith('//')) return candidate;
          if (url === base || url.startsWith(`${base}/`)) return candidate;
          return `${lead}${base}${url}${rest}`;
        })
        .join(',');
    };

    const walk = (node) => {
      if (node?.type === 'element') {
        for (const attr of URL_ATTRS[node.tagName] ?? []) prefix(node, attr);
        if (SRCSET_TAGS.has(node.tagName)) prefixSrcSet(node);
      }
      if (Array.isArray(node?.children)) for (const child of node.children) walk(child);
    };
    walk(tree);
  };
}
