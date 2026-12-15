/* Site-wide configuration for the restactd documentation site.
 *
 * INDEXABLE is the switch for search-engine visibility, mirroring restact-site. It applies only to
 * a build for https://restact.org (DOCS_SITE). Otherwise, or when it is false, astro.config.mjs adds
 * `<meta name="robots" content="noindex, nofollow">` to every page and the build writes a
 * disallow-all dist/robots.txt (the inline integration in astro.config.mjs). */
export const INDEXABLE = true;

export const SITE_TITLE = 'restactd';
export const SITE_DESCRIPTION =
  'Documentation for restactd, the reference host for REST:ACT: run sandboxed WebAssembly verbs over plain HTTP, with budgets, capabilities and run-as-caller identity.';

export const REPO_URL = 'https://github.com/restact/restactd';
/* The default ref for source links (blob, tree; the docs build can name a release tag instead), and the branch every edit link points at. */
export const REPO_BRANCH = 'main';
export const SPEC_URL = 'https://github.com/restact/restact';
/* The project site; the header's REST:ACT wordmark and its "restact.org" link go to it. */
export const SITE_HOME_URL = 'https://restact.org';

/* localStorage key holding the chosen theme: "light" or "dark". Absent means light; dark is opt-in.
   It is restact-site's key (THEME_KEY in its src/site.config.ts): under restact.org/docs the docs
   and the site share an origin, so one choice holds on both. On another origin it is just local. */
export const THEME_KEY = 'restact-theme';
