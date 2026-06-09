# ADR-0037 — The `:set` and `:list` representation accessors

- Status: accepted
- Date: 2026-06-07

## Context

[ADR-0031] shipped bare-path **accessor-verb dispatch**: a CRUD request on an object path dispatches
to a defined accessor verb, on by default (kill-switch `RESTACT_ACCESSOR_DISPATCH`), advertised as
`active-properties` + `bare-path-accessor-dispatch`. It wired four of the six reserved accessor names —
`GET`→`:get`, `PUT`/`PATCH`→`:update`, `POST`→`:create`, `DELETE`→`:delete` — and explicitly left the
other two **reserved but not dispatched**: `:set` (single-property / partial write) and `:list`
(collection enumeration). Deploy-time name/kind validation already covers all six (`get`/`list` must be
functions, `create`/`update`/`set`/`delete` actions), so a `:set`/`:list` verb could be deployed; it
just never auto-fired. TODO #8 calls for completing the set (the broader Collections query conventions +
the JSON:API representation remain deferred — see Consequences).

The gap was the HTTP trigger: `:get`/`:update`/`:create`/`:delete` map cleanly onto the standard
methods, but `:set` ("set a property") and `:list` ("list the members") have no *new* method to claim —
REST/ACT addresses objects by path, and a property is a member of an object's representation, not a
separate path, so there is no `/v1/<obj>/<prop>` single-property route to hang `:set` on.

## Decision

Dispatch `:set` and `:list` by giving each a **preference-ordered slot on an existing method**, so the
first accessor actually deployed handles the request:

| HTTP on `/v1/<obj>` | accessor preference order | kind |
|---|---|---|
| `GET` | `:get` (own representation) → `:list` (collection members) | function |
| `PUT` | `:update` (full replace) | action |
| `PATCH` | `:set` (partial / property write) → `:update` (full replace) | action |
| `POST` | `:create` | action |
| `DELETE` | `:delete` | action |

- **`:list` is the collection-enumeration GET handler.** On `GET /v1/<obj>` the host prefers `:get`
  (the object's own representation); if no `:get` resolves but `:list` does, it dispatches `:list` — the
  object is treated as a collection and the verb returns its members. An owner picks the role of a
  GET-able object by *which* accessor they deploy. (The `?meta=…` channel still takes precedence over
  both, as in [ADR-0031].)
- **`:set` is the partial/property-write PATCH handler.** REST/ACT maps the MOO "set a property" onto
  HTTP `PATCH` ("set the named members") — the request body names which properties to set, which
  generalizes single-property writes without inventing a property sub-route. `PATCH` prefers `:set`,
  then falls through to `:update`, so a `PATCH` still reaches a `:update`-only object (the pre-ADR-0031
  behavior is preserved). **`PUT` dispatches to `:update` only, never `:set`** — `PUT` is full replace.
- Both candidates for a method share a kind, so the existing dispatch machinery (input rules,
  idempotency, the accessor's own `execute` policy override, composition/budget) is unchanged; only the
  *resolution* step now tries a short list instead of one name.
- Advertised as a new feature token **`set-list-accessors`**, gated by the same
  `RESTACT_ACCESSOR_DISPATCH` kill-switch (on by default). `OPTIONS` now lists `PATCH` when `:set` *or*
  `:update` resolves.

## Rationale

- Reuses the existing reserved-name + dispatch mechanism ([ADR-0031]) — no new addressing, no new
  route, no new capability. The only code change is turning the per-method single accessor into a
  preference list.
- The `:get`→`:list` and `:set`→`:update` fall-throughs are **back-compatible**: an object that deploys
  only the ADR-0031 accessors behaves exactly as before. The new names activate only when deployed.
- Mapping `:set` to `PATCH` (partial update) rather than inventing `/v1/<obj>/<prop>` keeps object
  addressing intact (a path segment is always a child object, never a property) and matches the draft's
  `PATCH` = "partially updates" semantics; the verb decides whether it sets one member or several.

## Consequences

- `host/src/main.rs`: `accessor_for_method` returns `(VerbKind, &[&str])` (the preference list), and the
  dispatch loop invokes the first deployed candidate. `host/src/data_plane.rs`: `OPTIONS` advertises
  `PATCH` when `:set` or `:update` resolves. `host/src/discovery.rs`: the `set-list-accessors` feature.
  `openapi/x-restact-extension.schema.json`: the new `featureToken`. No WIT / `Executor`-trait change.
- Covered by `host/src/http_tests.rs` (`accessor_list_dispatches_on_get_when_no_get`,
  `accessor_get_precedes_list`, `accessor_set_dispatches_on_patch`,
  `accessor_patch_falls_back_to_update_when_no_set`, `accessor_put_does_not_dispatch_to_set`,
  `discovery_advertises_set_list_accessor_feature`) and `scripts/accessor-test.sh` on **both** executor
  backends (in-process + process isolation), incl. the `RESTACT_ACCESSOR_DISPATCH=off` omission.
- **Precedence is name-first, then ancestry.** The dispatch loop is `name` (outer) → ancestry walk
  (inner, in `resolve_kind`), so candidate-name preference is applied *before* ancestry specificity:
  each candidate resolves through the full ancestry, and the first candidate that resolves *anywhere*
  wins. A less-specific `:set` on a parent therefore preempts a more-specific `:update` on the `{id}`
  for a `PATCH` (test `accessor_name_preference_beats_ancestry_specificity`). This matches the
  "first deployed candidate handles it" intent; an owner who wants the entity-level handler to win
  should deploy the same accessor name there.
- **`:list` is a verb-computed member enumeration, distinct from the `GET /v1` object listing**
  ([ADR-0028]): the latter is the host's ACL-filtered, paginated object index; a `:list` accessor is an
  owner's function returning whatever shape it computes (it does *not* yet honor the deferred Collections
  query grammar). And because `GET` prefers `:get`, **deploying a `:get` on a path that already has a
  `:list` silently flips that path's GET from member-enumeration to own-representation, with no
  client-visible signal** — an authoring sharp edge worth knowing (deploy `:get` *xor* `:list` per path).
- **An accessor-mediated write shadows the object's lifecycle hooks** ([ADR-0035]). Because a CRUD
  request served by an accessor returns before the data-plane mutation path, `onCreate`/`onChange`/
  `onDelete` do **not** fire for writes handled by `:set`/`:update`/`:create`/`:delete` — the accessor
  *is* the write now and owns its side effects (it may invoke a hook itself via composition). This was
  already true for the ADR-0031 accessors; `:set` (PATCH) extends it. Covered by
  `accessor_mediated_write_does_not_fire_lifecycle_hook`.
- **Still deferred (TODO #8 / `DEFERRED.md`):** the broader **Collections** query conventions
  (`page_size`/`page_token`/`filter`/`order_by`, `read_mask`/`update_mask` field masks; the `GET /v1`
  listing already does `pageSize`/`pageToken`, ADR-0028) and the **JSON:API** alternative representation
  (`application/vnd.api+json`). This ADR is the accessor-completion slice only.
- **Alternative considered, rejected:** a dedicated `/v1/<obj>/<property>` single-property route for
  `:set` — rejected because it collides with object addressing (a path segment already names a child
  object), and `PATCH` already expresses "set named members" without new grammar. Also rejected: making
  `:list` a *separate* GET trigger keyed on a query param — the deploy-time choice (`:get` vs `:list`) is
  simpler and needs no request-side signal.

[ADR-0028]: 0028-object-collection-listing.md
[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0035]: 0035-lifecycle-hooks-on-crud.md
