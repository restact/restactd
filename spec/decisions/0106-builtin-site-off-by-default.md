---
status: superseded
superseded-by: [194]
summary: >-
  Superseded by ADR-0194. Made the built-in static site (20 fixed GET routes plus the repo_doc working-directory
  fallback) opt-in through HostBuilder::with_builtin_site() and RESTACT_BUILTIN_SITE; ADR-0194 removes the site, the
  builder method and the variable.
---
# ADR-0106 — The built-in static site is off by default: `HostBuilder::with_builtin_site()` and `RESTACT_BUILTIN_SITE` turn it on

This ADR (filed 2026-09-28) turned the reference host's demo website, 20 fixed `GET` routes plus the `repo_doc` fallback
that served six directories of the working directory, from always mounted into an opt-in: `HostBuilder::with_builtin_site()`
for an embedder and `RESTACT_BUILTIN_SITE`, read in `configure_host()` only, for the stock binary. With the site off, an
unmatched path got the host's ordinary 404.
[ADR-0194](0194-no-builtin-site.md) removed the site, `repo_doc`, the builder method and the variable: the host serves no
website, and the playground is a static page that calls a host across origins. Read ADR-0194 for the current behaviour,
including the one 404 body every unmatched path gets.
