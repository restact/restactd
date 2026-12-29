# docs-site

The public documentation site for restactd, built with Astro Starlight from the pages under `docs/`.

## Preview locally

Run these commands from the repository root. The local preview works without Docker.

```sh
mise install             # Node 24 and pnpm
./scripts/preview-docs.sh
```

Open [the preview](http://127.0.0.1:9191/restactd/) and press Ctrl-C to stop it.
The script runs `make docs-site-dev C4_EXPORT=run`. It installs the locked
dependencies, exports the C4 views with LikeC4 and starts the local server.
Set `DOCS_SITE_PORT` or `DOCS_BASE` to change the URL. To reuse existing exports
and show placeholders for missing views, run `make docs-site-dev C4_EXPORT=skip`.

After editing a page in `docs/`, run `make docs-site-sync` again. The sync script
copies the pages listed in `content.manifest.json`. See [the C4 model](../docs/architecture/c4-model.md)
for how the architecture diagrams are generated.

## Diagrams

To explore the model on its own, run `make c4-local` and open
[LikeC4](http://127.0.0.1:9190/). Set `C4_LOCAL_PORT` to change the port.
If a source change affects the model, run `make c4-gen` and commit the updated
`docs/architecture/c4/workspace.c4`. Run `make c4-validate` to check the model
and `make c4-export` to write the Mermaid files to `docs-site/build/c4/`.

On the docs site, click a diagram to open it at full size or use **Download SVG** to save it.
`rehype-mermaid` draws the SVGs in Chromium and `src/plugins/rehype-diagram-figure.mjs`
wraps each in a figure. The links work without browser JavaScript.

- **While editing**, `make docs-site-dev` serves the pages with live reload. The
  development middleware in `src/plugins/diagram-files.mjs` uses the request's
  `Referer` to find the linking page on the local server and extract its SVG.
  Opening a diagram URL directly without that header returns `404`.
- **To check the deployed layout**, stop the development server and run
  `make docs-site-preview`. The build exports the views with LikeC4 and renders
  them in Chromium. It writes standalone files under `dist/diagrams/`, so direct
  links work too. `astro preview` serves `dist/` on loopback at `DOCS_SITE_PORT`
  (default 9191).

## Keep the docs theme in sync

The docs follow the operating system until a reader chooses a different theme.
Switching back to the system theme resumes automatic updates. On restact.org,
the docs and the main site share the `restact-theme` preference. The GitHub
Pages mirror remembers its own choice.

To pick up design changes, run this from `docs-site/` with a trusted checkout
of [restact-site](https://github.com/restact/restact-site).

```sh
node scripts/sync-theme.mjs ../../restact-site
cd ..
make docs-site-check
```

Review and commit the updated tokens, wordmark, favicon, toggle and theme script.
They live in this repository so GitHub Pages can build on its own. Edit
`src/styles/theme.css` for Starlight layout and diagram styles. The code
highlighter reads its colors from the shared tokens.

## Source links

Source links point to `main` by default. Use `DOCS_REF=<tag or branch>` or pass
`--ref` to `scripts/sync-content.mjs` to choose a different revision. Release
builds use the release tag. The **Edit page** links always point to `main`.

## Checks

Run `make docs-site-check` for the full set of site checks.
It checks the model for drift (`make check-c4`), validates and exports it with
LikeC4, then syncs and builds the site. Next it runs `pnpm test` and
`pnpm contrast --check` to test the site tools and verify theme contrast.
Finally, it checks images, raw HTML and anchors in the source and checks
`dist/` for leaks and structural errors.

If Chromium won't start on Linux, run `pnpm exec playwright install-deps chromium`
once from `docs-site/`. With Docker, you can also set `DOCS_SITE_IN_IMAGE=1` to
build in the pinned Playwright image CI uses (`PLAYWRIGHT_IMAGE` in the Makefile).

| Check | What it guards |
| --- | --- |
| `scripts/gen-c4.mjs --check` | The committed `docs/architecture/c4/workspace.c4` equals what the source generates. |
| `scripts/check-images.mjs` | Every image a published page references exists, is small enough and has alternative text. |
| `scripts/check-no-innerhtml.mjs` | No raw-HTML sink in the site's own code. |
| `scripts/check-docs-anchors.mjs` | Every `file.md#anchor` link in a published page matches a heading that exists. |
| `scripts/check-public-leaks.mjs` | The built site contains nothing on the embargo list (`scripts/embargo.json`). |
| `scripts/check-site-build.mjs` | Every page in the manifest was built, the build log has no error, no page rendered as a bare title, and each copied page's Edit link names the source file it was copied from. |

`pnpm contrast` prints the contrast ratio of the theme's colour pairs.
