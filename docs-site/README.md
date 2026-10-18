# docs-site

The public documentation site for restactd, built with Astro Starlight from the pages under `docs/`.

```sh
mise install            # Node 24, pnpm, graft
make graft-build        # once per checkout: the call graph the C4 diagrams use
make docs-site-install  # dependencies and the headless Chromium that draws diagrams
make docs-site-dev      # http://127.0.0.1:9191/restactd/ (add C4_EXPORT=skip without Docker)
make docs-site-check    # the full gate
```

Pages are copied from `docs/` by `scripts/sync-content.mjs` using `content.manifest.json`; an edit under `docs/` needs `make docs-site-sync` again. How the C4 diagrams are made is on the architecture page `docs/architecture/c4-model.md`.

## Diagrams

The diagrams are Mermaid fences drawn to SVG at build time by `rehype-mermaid`. `src/plugins/rehype-diagram-figure.mjs` wraps each one in a figure, and `src/plugins/diagram-files.mjs` writes it again as a standalone file under `dist/diagrams/`. These steps parse only this build's own output at build time, never anything a visitor's browser runs.
