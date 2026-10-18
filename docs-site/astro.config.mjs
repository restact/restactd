// @ts-check
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightLinksValidator from 'starlight-links-validator';
import { unified } from '@astrojs/markdown-remark';
import rehypeMermaid from 'rehype-mermaid';
import rehypeDiagramFigure from './src/plugins/rehype-diagram-figure.mjs';
import diagramFiles from './src/plugins/diagram-files.mjs';
import rehypeBaseLinks from './src/plugins/rehype-base-links.mjs';
import { buildSidebar } from './scripts/sync-content.mjs';
import { C4_PALETTE } from './scripts/gen-c4.mjs';
import {
  INDEXABLE,
  SITE_DESCRIPTION,
  SITE_TITLE,
} from './site.config.mjs';

/* Deployment shape is a knob. GitHub Pages under a project repo serves at
   https://<owner>.github.io/<repo>/, and the workflow passes DOCS_SITE and DOCS_BASE from
   actions/configure-pages. The defaults are that same deployed shape, so a local build matches. */
const site = process.env.DOCS_SITE ?? 'https://stackumi.github.io';
const base = process.env.DOCS_BASE ?? '/restactd';

const manifest = JSON.parse(
  readFileSync(fileURLToPath(new URL('./content.manifest.json', import.meta.url)), 'utf8'),
);

/* The diagram plate (backdrop, ink, line) lives in theme.css as `--rd-plate*` tokens in its base
   `:root` block. They are never re-bound for the light scheme (a diagram keeps its own plate in
   both), which is what makes one build-time render correct in both. */
function themeTokens() {
  const css = readFileSync(
    fileURLToPath(new URL('./src/styles/theme.css', import.meta.url)),
    'utf8',
  );
  const rootBlock = css.slice(css.indexOf(':root {'), css.indexOf(":root[data-theme='light']"));
  /** @type {Record<string, string>} */
  const tokens = {};
  for (const [, name, value] of rootBlock.matchAll(/(--rd-[\w-]+)\s*:\s*([^;]+);/g)) {
    tokens[name] = value.replace(/\s+/g, ' ').trim();
  }
  return tokens;
}
const t = themeTokens();
/** @type {(name: string) => string} */
const token = (name) => {
  if (!t[name]) throw new Error(`theme.css has no ${name} token in its base :root block`);
  return t[name];
};
const plate = token('--rd-plate');
const plateInk = token('--rd-plate-ink');
const plateInkSoft = token('--rd-plate-ink-soft');
const plateLine = token('--rd-plate-line');
const sans = token('--rd-font-sans');
/* The element colours have one home: C4_PALETTE in scripts/gen-c4.mjs, which writes them into the
   DSL `styles` block. Structurizr's mermaid export bakes them into each node. */
const lit = C4_PALETTE.line;
const system = C4_PALETTE.system;
const container = C4_PALETTE.container;

/* While the site is not indexable, say so twice: a robots meta on every page (in `head` below) and
   a disallow-all robots.txt in the build output. */
const robotsTxt = {
  name: 'restactd:robots',
  hooks: {
    'astro:build:done': (/** @type {{ dir: URL }} */ { dir }) => {
      const body = INDEXABLE ? 'User-agent: *\nAllow: /\n' : 'User-agent: *\nDisallow: /\n';
      writeFileSync(new URL('robots.txt', dir), body);
    },
  },
};

export default defineConfig({
  site,
  base,
  trailingSlash: 'ignore',
  integrations: [
    diagramFiles(),
    robotsTxt,
    starlight({
      title: SITE_TITLE,
      description: SITE_DESCRIPTION,
      plugins: [
        /* The two hero actions in src/content/docs/index.mdx are excluded: the validator reads
           them from frontmatter and compares them with base-prefixed routes, but Starlight
           prefixes a hero action at render time. Writing the base into the frontmatter would
           double it. Both targets are manifest slugs and sync-content fails if one is missing. */
        starlightLinksValidator({
          exclude: ['/start/quickstart', '/concepts/overview', '/start/quickstart/', '/concepts/overview/'],
        }),
      ],
      logo: {
        light: './src/assets/restact-mark-light.svg',
        dark: './src/assets/restact-mark.svg',
        alt: '',
      },
      favicon: '/favicon.svg',
      pagefind: true,
      lastUpdated: false,
      credits: false,
      /* No editLink: the repository is private, so an "Edit page" link would 404 for readers. */
      customCss: [
        '@fontsource-variable/space-grotesk',
        '@fontsource-variable/jetbrains-mono',
        './src/styles/theme.css',
      ],
      components: {
        // Replaces the icon-only social links with text links to the project site and the
        // specification, plus the GitHub icon.
        SocialIcons: './src/components/SocialIcons.astro',
        // Adds the deployment base to the hero action links (see the component).
        Hero: './src/components/Hero.astro',
      },
      head: INDEXABLE
        ? []
        : [{ tag: 'meta', attrs: { name: 'robots', content: 'noindex, nofollow' } }],
      sidebar: buildSidebar(manifest),
    }),
  ],
  markdown: {
    /* Diagrams are drawn at BUILD time by rehype-mermaid driving headless Chromium through
       Playwright: no mermaid in the client bundle, diagrams present with scripting off.
       `inline-svg` keeps an inline <svg> so the stylesheet and the figure plugin can reach it.
       Rehype plugins run on @astrojs/markdown-remark's processor, hence `unified()`. */
    processor: unified({
      rehypePlugins: [
        [
          rehypeMermaid,
          {
            strategy: 'inline-svg',
            mermaidConfig: {
              securityLevel: 'strict',
              theme: 'base',
              fontFamily: sans,
              /* These reach what the generated C4 exports leave unstyled (the outer title, edges,
                 edge-label plate, markers) and any hand-written `graph` fence. Per-node colours
                 come from the `styles` block gen-c4.mjs writes into the DSL. */
              themeVariables: {
                darkMode: true,
                background: plate,
                primaryColor: system,
                primaryTextColor: plateInk,
                primaryBorderColor: lit,
                secondaryColor: container,
                tertiaryColor: plate,
                lineColor: plateInkSoft,
                textColor: plateInkSoft,
                mainBkg: system,
                nodeBorder: lit,
                nodeTextColor: plateInk,
                titleColor: plateInk,
                clusterBkg: 'transparent',
                clusterBorder: plateLine,
                edgeLabelBackground: plate,
              },
            },
          },
        ],
        [rehypeDiagramFigure, { plate }],
        [rehypeBaseLinks, { base }],
      ],
    }),
  },
});
