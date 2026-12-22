// @ts-check
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightLinksValidator from 'starlight-links-validator';
import starlightLlmsTxt from 'starlight-llms-txt';
import { unified } from '@astrojs/markdown-remark';
import rehypeMermaid from 'rehype-mermaid';
import rehypeDiagramFigure from './src/plugins/rehype-diagram-figure.mjs';
import diagramFiles from './src/plugins/diagram-files.mjs';
import rehypeBaseLinks from './src/plugins/rehype-base-links.mjs';
import { ecThemes } from './src/lib/ec-themes.mjs';
import { buildSidebar } from './scripts/sync-content.mjs';
import {
  INDEXABLE,
  REPO_BRANCH,
  REPO_URL,
  SITE_DESCRIPTION,
  SITE_TITLE,
} from './site.config.mjs';

/* Deployment shape is a knob. GitHub Pages under a project repo serves at
   https://<owner>.github.io/<repo>/, and the workflow passes DOCS_SITE and DOCS_BASE from
   actions/configure-pages. The defaults are that same deployed shape, so a local build matches. */
const site = process.env.DOCS_SITE ?? 'https://restact.github.io';
const base = process.env.DOCS_BASE ?? '/restactd';
/* Only the restact.org build is indexable; the GitHub Pages mirror of main stays out of search, so
   the two copies never compete. */
const indexable = INDEXABLE && site === 'https://restact.org';

const manifest = JSON.parse(
  readFileSync(fileURLToPath(new URL('./content.manifest.json', import.meta.url)), 'utf8'),
);

/* The diagram palette lives in theme.css as the `--c4-*` tokens in its base `:root` block, and
   scripts/gen-c4.mjs reads the same names for the DSL `styles`. They are never re-bound for the
   light scheme (a diagram keeps its own plate in both), which is what makes one build-time render
   correct in both. */
function themeTokens() {
  const css = readFileSync(
    fileURLToPath(new URL('./src/styles/theme.css', import.meta.url)),
    'utf8',
  );
  const rootBlock = css.slice(css.indexOf(':root {'), css.indexOf(":root[data-theme='light']"));
  /** @type {Record<string, string>} */
  const tokens = {};
  for (const [, name, value] of rootBlock.matchAll(/(--(?:c4|font)-[\w-]+)\s*:\s*([^;]+);/g)) {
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
const plate = token('--c4-plate');
const plateInk = token('--c4-ink');
const plateInkSoft = token('--c4-edge');
const plateLine = token('--c4-element-line');
const edgeLabel = token('--c4-edge-label');
const sans = token('--font-sans');
const system = token('--c4-element');
const container = token('--c4-focus');

/* The brand marks have one source, docs/images/. This copies the favicon cut into public/ (a
   git-ignored copy, never edited by hand). The header carries no mark: it is the REST:ACT wordmark,
   as on restact.org (src/components/SiteTitle.astro). It runs before Starlight's own setup. */
const brandAssets = {
  name: 'restactd:brand',
  hooks: {
    'astro:config:setup': () => {
      const from = (/** @type {string} */ f) => fileURLToPath(new URL(`../docs/images/${f}`, import.meta.url));
      const to = (/** @type {string} */ f) => fileURLToPath(new URL(f, import.meta.url));
      mkdirSync(to('./public'), { recursive: true });
      copyFileSync(from('restact-favicon.svg'), to('./public/favicon.svg'));
    },
  },
};

/* While the site is not indexable, say so twice: a robots meta on every page (in `head` below) and
   a disallow-all robots.txt in the build output. */
const robotsTxt = {
  name: 'restactd:robots',
  hooks: {
    'astro:build:done': (/** @type {{ dir: URL }} */ { dir }) => {
      const body = indexable ? 'User-agent: *\nAllow: /\n' : 'User-agent: *\nDisallow: /\n';
      writeFileSync(new URL('robots.txt', dir), body);
    },
  },
};

export default defineConfig({
  site,
  base,
  trailingSlash: 'ignore',
  integrations: [
    brandAssets,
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
        /* Emits llms.txt, llms-small.txt and llms-full.txt, rendered from the content collection, not
           from the built pages. The files repeat the docs text, so the leak scan covers them. llms-small
           leaves the 404 page out through `exclude`. `customSelectors` drops the heading anchors' hidden
           "Section titled" text from both files. */
        starlightLlmsTxt({
          projectName: 'restactd',
          description: SITE_DESCRIPTION,
          exclude: ['404'],
          customSelectors: { all: ['.sl-anchor-link'] },
        }),
      ],
      favicon: '/favicon.svg',
      pagefind: true,
      /* Code blocks sit on the recessed surface (--sunk) with a --sunk-head strip, as restact-site's
         CodeBlock does. The frame colours are the theme tokens; the syntax themes are quiet. */
      expressiveCode: {
        themes: ecThemes,
        useStarlightDarkModeSwitch: true,
        useStarlightUiThemeColors: true,
        styleOverrides: {
          borderRadius: '14px',
          borderColor: 'var(--line)',
          codeBackground: 'var(--sunk)',
          codeFontFamily: 'var(--font-mono)',
          codeFontSize: '0.875rem',
          frames: {
            editorTabBarBackground: 'var(--sunk-head)',
            editorActiveTabBackground: 'var(--sunk-head)',
            editorActiveTabBorderColor: 'var(--line)',
            editorTabBarBorderBottomColor: 'var(--hair)',
            terminalTitlebarBackground: 'var(--sunk-head)',
            terminalTitlebarBorderBottomColor: 'var(--hair)',
            terminalBackground: 'var(--sunk)',
            frameBoxShadowCssValue: 'none',
          },
        },
      },
      lastUpdated: false,
      credits: false,
      /* Pages are copied from docs/ and carry their own `editUrl` (scripts/sync-content.mjs). This base
         covers the hand-written pages under docs-site/src/content/docs; the 404 opts out. */
      editLink: { baseUrl: `${REPO_URL}/edit/${REPO_BRANCH}/docs-site/` },
      customCss: [
        '@fontsource-variable/space-grotesk',
        // The header wordmark and its label, in restact-site's face.
        '@fontsource-variable/public-sans',
        '@fontsource-variable/jetbrains-mono',
        './src/styles/theme.css',
      ],
      components: {
        // Replaces the icon-only social links with text links to the project site and the
        // specification, plus the GitHub icon.
        SocialIcons: './src/components/SocialIcons.astro',
        // The REST:ACT wordmark (to the main site) and "restactd docs" (to the docs home), on the
        // brand band as restact-site's masthead.
        SiteTitle: './src/components/SiteTitle.astro',
        // Light unless the visitor chose dark, and a two-state toggle, as on restact-site.
        ThemeProvider: './src/components/ThemeProvider.astro',
        ThemeSelect: './src/components/ThemeSelect.astro',
        // Adds the deployment base to the hero action links (see the component).
        Hero: './src/components/Hero.astro',
      },
      head: indexable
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
                primaryBorderColor: plateLine,
                secondaryColor: container,
                tertiaryColor: plate,
                lineColor: plateInkSoft,
                textColor: edgeLabel,
                mainBkg: system,
                nodeBorder: plateLine,
                actorBorder: plateLine,
                actorLineColor: plateInkSoft,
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
