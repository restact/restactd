# How the diagrams are made

The architecture diagrams are generated from the repository on every build of this site. Nothing is drawn by hand, so a diagram cannot show a module that no longer exists or miss one that does.

## Sources

A generator script reads the repository and writes one Structurizr DSL workspace.

- **Context and containers** come from files. A component is present only when its source is: the OIDC provider needs the OIDC module, PostgreSQL needs the `pg` module, and so on. The system description is the first paragraph of the README. The containers come from the crate and example directories.
- **Host components** come from the modules under `host/src`: one component per module, with its description taken from the module's leading doc comment. Test files are excluded.
- **Relationships between components** come from the code-intelligence tool graft. Graft extracts the import edges between modules (`use crate::…`) into `graft/.graph/wiring.json`. Each arrow is labelled `uses (≈N calls)`, where N counts graft's call edges for that pair of modules. The `HostComponents` overview hides arrows under 8 calls. A group view shows its members plus the neighbours joined to a member by an arrow of at least 8 calls.
- **Groups** come from the concept notes in `docs/graft-concepts/`. Each note lists the files of one concern. A module belongs to the first group, in a fixed priority order, that lists it, and modules in none go to support. A group with more than 12 members is split into numbered views in module-name order.
- **Deployment** comes from the `Dockerfile` and the compose files.

If a required source is missing, the generator exits with an error that names the path. If the call graph is missing, it tells you to run `make graft-build`. Output is sorted and has no timestamps, so two runs on the same tree are byte-identical.

## From DSL to page

1. The generator writes `docs-site/build/c4/workspace.dsl`.
2. Structurizr exports each view to Mermaid with `export -format mermaid`, run from a Docker image pinned by digest.
3. The site build replaces each `<!-- c4:ViewKey -->` line in the architecture pages with the matching diagram. A marker ending in `*`, such as `<!-- c4:HostSupport* -->`, embeds every numbered view of that name (`HostSupport1`, `HostSupport2`, …).
4. The Mermaid renders to SVG at build time.

The files under `docs-site/build/` are build output and are not committed. The call graph is a local cache for the same reason, so the generator needs a local `make graft-build` first.

## Build the site locally

You need the tools in `mise.toml` (`mise install` gives Node 24, pnpm and graft) and Docker for real diagrams. `make docs-site-install` installs the site's dependencies and also downloads the headless Chromium that draws the diagrams; it draws them even when `C4_EXPORT=skip` replaces the C4 views with placeholders.

```sh
make graft-build                       # once per checkout: builds the call graph
make docs-site-install                 # dependencies and the diagram browser
make c4-gen                            # writes docs-site/build/c4/workspace.dsl
make c4-local                          # serves the Structurizr views for browsing
make docs-site-dev C4_EXPORT=skip      # site dev server with placeholders, no Docker
make docs-site-dev                     # dev server with real diagrams (needs Docker)
```

The dev server listens on `http://127.0.0.1:9191/restactd/`. It serves the copy of the pages under `docs-site/src/content/docs/`, so an edit under `docs/` shows up only after you run `make docs-site-sync` again. `C4_EXPORT=skip` lets you edit pages without Docker. The generator has its own self-test in `docs-site/scripts/`.

## Changing what the diagrams show

To change a group, edit the concept note that lists the files. To change an edge, change the code: the diagram reports the calls that exist. To change a description, edit the module's doc comment; if the comment cannot be made to read well on its own, add an entry for the module to `docs-site/c4-descriptions.json`. Do not edit the generated files.
