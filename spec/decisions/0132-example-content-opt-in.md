---
status: accepted
amends: [24, 25, 47, 106, 118]
summary: >-
  The example content startup seeds (demo verbs, JS and Python example verbs and their backing
  objects, docs objects, renderers) is off by default everywhere, including the image. One switch,
  RESTACT_EXAMPLES, turns it on; the runners are not example content. The audit follows the switch,
  and a caller's instance under an exact bootstrap binding object is host-bootstrap, not counted.
---
# ADR-0132 — Example content is opt-in: `RESTACT_EXAMPLES` (restact#677)

Accepted 2026-10-27 (Chris). Driven by restact#677. Amends ADR-0024 and ADR-0025 (the example
verbs those tiers bootstrapped by default), ADR-0106 (D2/D3 say the bootstrap runs on every host), ADR-0047 (what `POST /admin/reset` re-runs) and
ADR-0118 D11 (what the audit counts). No feature token, no discovery change, and nothing here
changes the draft, the WIT package, the x-restact schema or a registry.

## D1 — One switch, off by default

`RESTACT_EXAMPLES` is read with the strict boolean the other flags use (`1` or `true`, trimmed,
case-insensitive); anything else, including a typo, reads as off and the host starts. When it is
off, startup seeds none of: `demo:run` and `demo:other`, the JavaScript and Python example verbs from
`site/examples` and their backing objects (`counters`), the `docs/<page>` objects, and
`docs:renderHTML` and `docs:renderPDF`. The default is the same for the container image, which sets
nothing.

The JavaScript and Python runners are the scripting tiers, not examples. Their registration does not
depend on the switch: with it off, a `PUT text/javascript` deploy works whenever the runner file is
there.

`POST /admin/reset` re-runs the whole startup bootstrap (ADR-0047), so it follows the switch. Turning
the switch off deletes nothing: objects an earlier start seeded stay and are simply not seeded again.

The switch is read in one place, `BootPaths::from_env`. The server's bootstrap and the audit's
description of it (`BootPaths::seeds`) both take it from there, so they cannot disagree: with the
switch off, bootstrap seeds nothing and the audit classes nothing `host-bootstrap`.

The local demo targets (`make run`, `make run-release`, `make docker-run`, `make docker-run-d`,
`scripts/demo.sh`) set it, and the black-box harness defaults it on.

## D2 — A caller's instance under an exact bootstrap binding object

The `counters` backing object that bootstrap creates is anonymous, and the example action
`counters/{id}:increment` makes callers write `counters/<id>` beneath it. Under the ancestor-creation
guard that is a claimed ancestor owned by someone else. A claim is listed with class `host-bootstrap`,
naming the ancestor and not counted, when the claiming ancestor matches the object bootstrap writes
by the same exact rule the audit already applies to bootstrap objects, and every foreign descendant is
a direct child (`counters/<id>`) of an object that a bootstrap action verb is bound to by a `{id}`
segment.

The direct-child, `{id}`-bound condition is what reconciles this with ADR-0118 D11, which counts an
extra anonymous object under a bootstrap object: `docs` has no bound action, so a foreign object
there stays counted, and only the instance space a bootstrap action creates by design is exempt. The
bound verb must also be stored exactly as bootstrap deploys it; a redeployed `counters/{id}:increment`
makes the claim count. The line says the instances sit under the bootstrap object; it does not say
bootstrap wrote them.

Anything else counts as before: an ancestor with an extra attribute, another owner or a policy, an
ancestor bootstrap would not write (the switch is off), a deeper descendant, or a foreign object under
`docs/` (which bootstrap does not bind an action to). The rule fails safe: a doubt is a counted
finding.
