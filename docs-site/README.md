# docs-site

The public documentation site for restactd, built with Astro Starlight from the pages under `docs/`.

```sh
mise install            # Node 24, pnpm
make docs-site-install  # dependencies and the headless Chromium that draws diagrams
make docs-site-dev      # http://127.0.0.1:9191/restactd/ (add C4_EXPORT=skip without Docker)
make docs-site-preview  # build with the real diagrams, then serve dist as deployed (needs Docker)
make docs-site-check    # the full gate
```

Pages are copied from `docs/` by `scripts/sync-content.mjs` using `content.manifest.json`; an edit under `docs/` needs `make docs-site-sync` again. How the C4 diagrams are made is on the architecture page `docs/architecture/c4-model.md`.

## Diagrams

The diagrams are Mermaid fences drawn to SVG at build time by `rehype-mermaid`. `src/plugins/rehype-diagram-figure.mjs` wraps each one in a figure, and `src/plugins/diagram-files.mjs` writes it again as a standalone file under `dist/diagrams/`. `make docs-site-dev` answers the full-size links from the page that linked to them; `make docs-site-preview` builds the site (Docker for the C4 export, Chromium for the Mermaid drawing) and serves `dist` with `astro preview` on loopback, port `DOCS_SITE_PORT` (default 9191), which is the closest check to the deployed site. The step that writes the files parses only pages this site's own build or dev server produced, never anything a visitor's browser runs.

## Source links

Source-file links in the pages point at `main`. `DOCS_REF=<tag or branch>` (or `--ref` on `scripts/sync-content.mjs`) points them at that ref instead; the release build sets it to the release tag. The "Edit page" links stay on `main`.

## Checks

`make docs-site-check` is the gate. It runs, in order: the C4 drift check (`make check-c4`), Structurizr validation and export, the sync and build, `pnpm test` (unit tests and the selftests of the checks below), the image, raw-HTML and anchor guards against the sources, then the leak scan and structure check against `dist/`, and `pnpm contrast --check` (the theme's colour pairs against their floors). On Linux, if Chromium fails to start, run `pnpm exec playwright install-deps chromium` once, or set `DOCS_SITE_IN_IMAGE=1` to run the build in the pinned Playwright image (`PLAYWRIGHT_IMAGE` in the Makefile; needs Docker), which is what CI does.

| Check | What it guards |
| --- | --- |
| `scripts/gen-c4.mjs --check` | The committed `docs/architecture/c4/workspace.dsl` equals what the source generates. |
| `scripts/check-images.mjs` | Every image a published page references exists, is small enough and has alternative text. |
| `scripts/check-no-innerhtml.mjs` | No raw-HTML sink in the site's own code. |
| `scripts/check-docs-anchors.mjs` | Every `file.md#anchor` link in a published page matches a heading that exists. |
| `scripts/check-public-leaks.mjs` | The built site contains nothing on the embargo list (`scripts/embargo.json`). |
| `scripts/check-site-build.mjs` | Every page in the manifest was built, the build log has no error, no page rendered as a bare title, and each copied page's Edit link names the source file it was copied from. |

`pnpm contrast` prints the contrast ratio of the theme's colour pairs.
