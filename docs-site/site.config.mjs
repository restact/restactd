/* Site-wide configuration for the restactd documentation site.
 *
 * INDEXABLE is the single switch for search-engine visibility, mirroring restact-site. While it
 * is false, astro.config.mjs adds `<meta name="robots" content="noindex, nofollow">` to every page
 * and the build writes a disallow-all dist/robots.txt (the inline integration in astro.config.mjs). Flip it to
 * true at launch. */
export const INDEXABLE = false;

export const SITE_TITLE = 'restactd';
export const SITE_DESCRIPTION =
  'Documentation for restactd, the reference host for REST:ACT: run sandboxed WebAssembly verbs over plain HTTP, with budgets, capabilities and run-as-caller identity.';

export const REPO_URL = 'https://github.com/stackumi/restactd';
export const SPEC_URL = 'https://github.com/stackumi/restact-specs';
/* The project site; the header links to it with the label "restact.org". */
export const SITE_HOME_URL = 'https://restact.org';
