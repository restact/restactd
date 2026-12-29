# How the diagrams are made

The diagrams come from one [LikeC4](https://github.com/likec4/likec4) model. Open the [system context](c4-context.md) to see who calls restactd, or [host components](c4-components.md) to trace a dependency between Rust modules.

The generator reads the source tree and writes `docs/architecture/c4/workspace.c4`. When you move a module or change a dependency, the diff shows which diagrams changed. The checks below catch a stale model before publication.

## What each part comes from

| Part of the model | Derived from | Rule |
| --- | --- | --- |
| System description | `README.md`, or `docs-site/c4-descriptions.json` | The `system` entry of the override file whenever it is present. Otherwise the whole sentences of the first prose paragraph that fit in 160 characters, with the title and badges skipped and markdown removed. |
| People | Fixed, plus `cli/src/mcp` | A client and a verb author always; an AI agent when the `restact mcp` bridge module exists. |
| Containers | Directories | The host, the verbs and the object store always; the JavaScript runner when `examples/js-runner` exists and the Python runner when `examples/py-runner` exists. The host's technology line carries the Wasmtime version from `host/Cargo.toml`. |
| External systems | Files | An external system appears only when its source does: the identity provider needs `host/src/oidc.rs` or `host/src/oidc/`, PostgreSQL needs `host/src/pg`, outbound origins need `host/src/egress.rs`, telemetry needs `host/src/telemetry`, the secrets backend needs `docker-compose.openbao.yml`, and the conformance suite needs `conformance/Cargo.toml`. |
| Host components | `host/src` | One component per `.rs` file or subdirectory. Test files, modules the crate root declares under `#[cfg(test)]`, and the `tests` and `bin` directories are left out. |
| Component description | The module's leading `//!` comment | The first sentence of the first paragraph, with markdown and references to internal documents removed, cut at 120 characters with a trailing `…`. A module whose comment cannot be made to read well on its own gets an entry in `docs-site/c4-descriptions.json`. |
| Groups | `docs/architecture/subsystems/*.md` | Each subsystem note lists the files of one concern under `sources:` in its frontmatter. A module belongs to the first group, in a fixed priority order, that lists its file or a path inside its directory. Modules in none go to Support. Every listed path must exist, or the generator fails and names the note and the path. |
| Arrows between components | The crate source | A lexical scan counts the references from each module to each other module: the names a `use` brings in, qualified paths such as `store::Store::new`, and later uses of an imported name. Comments, strings and `#[cfg(test)]` items are not counted, and method calls are not seen. An arrow exists when a non-test `use` links two modules, or when the references between them reach the minimum weight. The crate root `lib.rs` is the component `lib`. Each module arrow means `uses`. The static diagrams omit this repeated label. |
| Which arrows show | `--min-weight` (default 35) | A host arrow whose ordered pair of modules has fewer references than that is minor. The `HostComponents` overview hides minor arrows. A group view shows its members and the neighbours joined to a member by a non-minor arrow. Arrows in the client core and the bridge are never minor. |
| Split views | Member count | A group of more than 12 members becomes numbered views (`HostSupport1`, `HostSupport2`, …) over the module names in sorted order. |
| restact mcp components | `cli/src/mcp` | The same module rule as the host, without groups. One scan of `cli/src` serves the bridge and the client core. |
| Client core components | `cli/src` | The same module rule as the host, without groups, when `cli/Cargo.toml` exists. The crate root `lib` and the `testing` support module are left out. The bridge builds on the core (a library) and reaches its `host` module; the core has no edge to the host, because the bridge process makes the HTTP calls. |
| Deployment | `Dockerfile`, `docker-compose.postgres.yml`, `docker-compose.openbao.yml` | The model lists the image and each Compose service. The deployment view also shows which hosts share PostgreSQL and how the OpenBao example passes its token to the host. |

## Colours

The accent outline marks restactd in the context view and the host in the container and deployment views. Other colours distinguish clients, external systems and internal components. The generator and the site read the `--c4-*` tokens in `docs-site/src/styles/theme.css`. LikeC4 derives its own shades for the interactive diagrams.

## From DSL to page

1. `make c4-gen` reads the source and writes the LikeC4 model. Commit that file with the code change.
2. `make check-c4` regenerates the model in memory and reports the first line that differs. This check needs only Node. If a subsystem note points to a missing file, the error names the note and the path.
3. `make c4-validate` checks the model with LikeC4. `make c4-export` reads the views LikeC4 computes and writes a Mermaid file for each one under `docs-site/build/c4/`. These files are build output.
4. The site replaces each `<!-- c4:ViewKey -->` marker with the matching diagram. A marker such as `<!-- c4:HostSupport* -->` includes every numbered view in that group.
5. Chromium renders the diagrams as SVG during the build. Readers can open the full-size drawings without running LikeC4.

## Build the site locally

Run `mise install` from the repository root to get Node and pnpm. Then choose the preview you need.

```sh
make docs-site-install   # Install the site dependencies and Chromium
make c4-local            # Explore the model in LikeC4
make docs-site-dev       # Read the diagrams alongside the docs
make docs-site-preview   # Serve the built site, including the full-size SVGs
```

Each preview starts a server. Stop it with Ctrl-C before starting the next one. LikeC4 listens on `http://127.0.0.1:9190/`. The docs site uses `http://127.0.0.1:9191/restactd/`.

The site serves a copy of the Markdown. After you edit a file under `docs/`, run `make docs-site-sync` in another terminal to refresh that copy. For a quick prose review, `make docs-site-dev C4_EXPORT=skip` reuses the most recent export and shows placeholders for missing views. Run `make docs-site-check` before publishing. It checks the model, builds the site with real diagrams and tests the result.

## Changing what the diagrams show

- **Groups.** Update the subsystem note's `sources:` list when you move a file or change its group. A missing path stops the generator.
- **Arrows.** The generator counts references in the code. An arrow appears in the overview once its reference count reaches 35.
- **Descriptions.** Edit the module's doc comment or add an entry to `docs-site/c4-descriptions.json`.
- **Colours.** Edit the `--c4-*` tokens.

Run `make c4-gen` and commit the DSL with the change. Do not edit the generated file by hand.
