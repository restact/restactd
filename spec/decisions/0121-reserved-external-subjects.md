---
status: accepted
amends: [26, 52]
summary: >-
  A subject from OIDC or the trusted identity header is refused 401 when it starts with a reserved
  prefix (RESTACT_RESERVED_SUBJECT_PREFIXES, HostBuilder::reserve_subject_prefix) or contains ':',
  U+FF1A, whitespace or a format character; RESTACT_EXTERNAL_SUBJECT_ALLOW relaxes only the colon and
  whitespace rules. HS256 is exempt. Control characters are refused on every ordinary path.
---
# ADR-0121 — Reserved subjects from external identity sources (restact#325)

Accepted 2026-10-18 (Chris, on PR #409); not yet implemented. Driven by restact#325. Amends ADR-0026 (its "flat
subject namespace" trade-off, which this partly enforces in code) and ADR-0052 §3 (`HostBuilder` gains
a fourth method). Extends the reservation list that ADR-0109 D8 and restact#276 started. No feature
token and no discovery change: like every ADR-0026 mode this is deployment auth config, and
advertising it would publish the namespaces an embedder reserved.

## Context

The host has four ordinary authentication paths (ADR-0026, ADR-0092): the trusted identity header,
an OIDC/JWKS bearer, an HS256 bearer, and the HS256 path-scoped sub-token. All four yield the same
`Principal`, and its subject is a flat string. A `sub:` matcher, an `$owner`, a `prop:` value and
provenance compare it byte for byte, whichever path produced it.

An embedder that mints HS256 subjects in a namespace gives the namespace meaning. stackumi mints
`agent:<workspace>:<slug>` for the agents it runs. Its policies, its verbs (`ws_agentRest.js`,
`ws_agentResume.js`) and its UI (`principals.ts`, `admitsAgent.ts`, `taskScope.ts`) treat any subject
that starts with `agent:` as one of those agents. The OIDC path takes the subject from a configurable
claim (`RESTACT_OIDC_SUBJECT_CLAIM`); the trusted header takes whatever the proxy forwards. If an
operator maps the claim to `preferred_username` on an IdP with self-registration, or runs the host
behind a proxy that forwards a username, a user can register `agent:w1:helper` and authenticate as
that agent. They then own what the agent owns, pass its `sub:` grants, and look like the agent to
every verb and screen that classifies by prefix.

Two reservations exist today in `reserved_subject_refused` (`host/src/lib.rs`), on every ordinary
path: the exact subject `anonymous` (restact#276), and the prefix `client:` while the host advertises
`delegated-client-actors` (ADR-0109 D8). Neither is configurable. ADR-0026 recorded the shared
namespace as a known trade-off, left to a deployment rule ("one identity source per subject
namespace"). This ADR puts the part of that rule that #325 needs into code.

Chris approved the direction on 2026-10-18: an embedder reserves subject prefixes through
`HostBuilder` and an environment variable, and a reserved prefix is refused when the subject comes
from OIDC or the trusted header but allowed on HS256. He asked that the design also weigh a simpler
rule: a set of characters an external subject may not contain, `:` among them.

### What issuers put in `sub`

A character rule is only cheap if ordinary IdPs never use the refused characters. Documented or
source-checked `sub` formats, 2026-10-18:

| Issuer | `sub` | `:` | Whitespace |
|---|---|---|---|
| Google | numeric string | no | no |
| Microsoft Entra ID | pairwise opaque base64url | no | no |
| Okta | user id `00u…` (org server), login (custom server) | no | no |
| Auth0 | `<connection>\|<id>`, e.g. `auth0\|…`; M2M `<client_id>@clients` | no | no |
| Keycloak | UUID | no | no |
| Zitadel | numeric id | no | no |
| Casdoor | user UUID (`object/token_jwt.go`) | no | no |
| AWS Cognito | UUID | no | no |
| Dex | base64url | no | no |
| Keycloak, federated user not imported | `f:<provider-id>:<external-id>` (`StorageId.java`) | yes | no |
| Tailscale tsidp | `userid:<n>` (`tailcfg.UserID.String()`) | yes | no |
| GitHub Actions | `repo:<org>/<repo>:ref:refs/heads/main`, `…:environment:<name>` | yes | no |
| GitLab CI | `project_path:<group>/<project>:ref_type:branch:ref:main` | yes | no |
| Kubernetes service account | `system:serviceaccount:<ns>:<name>` | yes | no |
| SPIFFE JWT-SVID | `spiffe://<trust-domain>/<path>` | yes | no |

Interactive-user IdPs keep `:` out of their default `sub`, except Keycloak federation without import
and tsidp; workload-identity issuers use it as a separator on purpose. None puts whitespace in `sub`;
that appears when the claim is remapped to a display name (`name`), which is neither unique nor
stable. The #325 attack needs a value the user picks (a username, an email, a display name). A prefix
list closes it for the namespaces an embedder names. A `:` ban closes it for every colon-shaped
namespace, listed or not, and in exchange refuses the workload issuers until the operator opts out.

### The subject grammar

`Subject::parse` (`policy.rs`) strips `sub:` once, so `sub:system:serviceaccount:ns:sa` is
unambiguous: no matcher grammar is confused by `:` in a subject (the admin and reown lists split on
`,`, `claim:<k>=<v>` on `=`). A `:` only gets in the way of putting a subject into a request path,
where `handle_v1` splits off the verb at the last `:`. The host never does that, so this is no
security argument for the ban.

Control characters do matter to the host. NUL separates the parts of the idempotency key
(`invoke.rs`), and PostgreSQL's informational owner column for that key is its text up to the first
NUL (`pg/shared.rs` `ck_owner`). Object attributes, `$owner` included, are `jsonb` on PostgreSQL,
which cannot hold `\u0000`, so a NUL subject is a valid `$owner` on Mem and Fs and a failed write on
PostgreSQL. No IdP issues control characters. The trusted header can carry only a tab: `HeaderValue`
refuses the other C0 controls and DEL, and the `to_str()` in `principal_from_trusted_headers` treats
any non-ASCII value, C1 included, as an absent header.

## Decisions

**D1 — Two tiers in one check.** The reservation check stays one function at the same three returns
of `authenticate_request_inner`, and now also receives the mechanism it already reports beside the
principal (`trusted-header`, `oidc`, `hs256`).

Host rules, on every ordinary path, not configurable:

- the exact subject `anonymous` (restact#276, unchanged);
- the prefix `client:` while delegation is live (ADR-0109 D8, unchanged, including its fail-closed
  read outside the router task-local);
- a control character, Unicode category Cc (U+0000 to U+001F, U+007F to U+009F), tab included. New;
  see D7.

External rules, only when the mechanism is `oidc` or `trusted-header`:

- a reserved prefix (D3), always;
- a format character, Unicode general category Cf (bidi controls, zero-width characters, the BOM, tag
  characters), always (D4);
- `:` or its fullwidth look-alike `：` (U+FF1A) anywhere in the subject, unless relaxed (D4);
- Unicode whitespace (`char::is_whitespace`) anywhere in the subject, unless relaxed (D4). Both paths
  already trim the ends, so in practice this is interior whitespace.

The HS256 bearer and the sub-token are exempt from the external rules. A secret holder can mint any
subject by design (ADR-0017), and that is how an embedder's own agents arrive. The delegated principal
(ADR-0109 D4) is not rechecked: its subject is the grant's, which passed these rules when the granting
user authenticated, and it keeps its own `anonymous` check.

The check reads `Principal.subject` as stored, after the mechanism's own trimming, as bytes and
case-sensitively, the way every matcher and `$owner` comparison reads it; no Unicode normalization.
Rules run host rules first, then reserved prefix, format character, colon, whitespace. The order only
picks the class the log names: `agent:x` under a reserved `agent:` logs `reserved-prefix`.

**D2 — Refuse, never rewrite.** A subject that breaks a rule is refused before any store access. The
host does not rewrite or prefix it. The refusal is handled exactly as a credential that failed to
verify on the same surface, so it reveals nothing a forged token would not. On `/v1`, `/mcp` and the
exchange that is a `401`, never a downgrade to anonymous (ADR-0026's fail-closed rule for OIDC). As in
ADR-0109 D8, the body is byte-identical to the invalid-credential `401` the same path already answers:

- OIDC: `OIDC token verification failed`;
- trusted header: `the credential is not accepted`;
- HS256 (host rules only): `invalid bearer token: signature mismatch`.

`restact_code` stays `unauthorized`. The body never names the rule, a prefix or the subject. A caller
who can choose their own subject can still learn whether a prefix is reserved by trying it (`401`
against success). Under the colon default every colon subject is refused alike, so that probe only
works for a prefix without `:`, or under `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`. Knowing that a prefix
is reserved grants nothing.

Every caller of `authenticate_request_inner` gets the refusal: each `/v1` route; the remote `/mcp`
facet, as a tool result with `isError: true` and `restact_code` `unauthorized`; and the exchange's
`actor_token` (`grants.rs` `classify_bearer`), as the constant `401 invalid_grant`, counted toward the
exchange failure limit like any bad proof.

Custom routes are, today, the one surface where a refusal does not answer `401`.
`custom_route_handler` runs the handler as `Principal::anonymous()` for any credential that fails to
verify (ADR-0094 A1); only a delegated-audience bearer is refused there. A reserved or ill-formed
subject gets the same treatment, which keeps it indistinguishable from a forged token. This fails
closed: a refused caller gets no more than one who sends no credential, and
`RouteContext::mediated_call` refuses anonymous. Answering `401` for the reservation alone would be an
oracle. restact#419 (Chris, 2026-10-18) removes the exception: custom routes will answer `401` for
any credential that is sent but fails, a refused subject included, amending ADR-0094 A1.

**D3 — Reserved prefixes.** Two sources, combined as a union:

- `RESTACT_RESERVED_SUBJECT_PREFIXES`: comma-separated, each entry trimmed, empty entries ignored;
  unset or blank adds nothing. An entry that still contains whitespace or a control character after
  trimming is a boot error naming the entry (`fatal:` on `TARGET_BOOT`, non-zero exit). It is read in
  `serve()` with the other auth variables, so it applies to the stock binary and to every embedder.
- `HostBuilder::reserve_subject_prefix(prefix: impl Into<String>) -> Self`, consuming and chainable
  like the other three methods. Its entries are checked in `serve()`, with the env entries, against
  the same rule; an empty string is an error here rather than ignored, since an empty prefix would
  reserve every subject. A bad entry is a boot error. `register_route` warns and skips a bad method
  instead; a skipped reservation would be a silent hole, so this one fails closed.

Neither source can remove the other's entries, and `RESTACT_EXTERNAL_SUBJECT_ALLOW` cannot remove
any: the list is a floor the operator cannot lower without changing the embedder's code. Matching is
`subject.starts_with(prefix)`. The docs recommend ending a prefix with its separator, `agent:` rather
than `agent`, which would also reserve `agentur@example.com`.

`anonymous` and `client:` do not join this list. Both apply to HS256 as well, `client:` carries a
condition (delegation live), and `anonymous` is an exact match. Folding them in would change their
scope or make the list carry per-entry modes, so they stay host rules and cannot be removed. Only the
parent authenticates, so the process-isolation worker needs neither source.

**D4 — Character rules on by default, with an operator opt-out.** `RESTACT_EXTERNAL_SUBJECT_ALLOW` is
a comma-separated list of tokens from `colon` and `whitespace`: `colon` relaxes `:` and U+FF1A
together, `whitespace` relaxes whitespace. Entries are trimmed; unset or blank relaxes nothing. An
unknown token is a boot error naming it, so a typo cannot leave an operator thinking a rule is relaxed
when it is not. The variable cannot relax the control-character rule, the format-character rule or
any reserved prefix.

All default to on. `:` separates every namespaced machine identity, so the default also protects
namespaces nobody listed. U+FF1A goes with it because it is drawn as a colon: without it,
`agent：ws：slug` would pass, not start with `agent:`, and still read as an agent. Interior whitespace
means a display-name claim, which merges two people with the same name into one principal. No
interactive IdP in the table produces any of these.

Format characters have no opt-out: no IdP issues them in `sub`, and in an identifier their only effect
is to make two different subjects render alike (a zero-width space, a bidi override). The cost: a
username claim in a script that needs ZWNJ or ZWJ (Persian, several Indic scripts), or a display name
with an emoji ZWJ sequence, is refused; such a deployment maps the subject claim to an opaque id.

An operator whose IdP issues colon subjects (GitHub Actions, GitLab CI or Kubernetes workload tokens,
SPIFFE, tsidp, Keycloak federation without import) sets `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`, and
the embedder's prefixes still hold. There is no `HostBuilder` method for the character rules, and the
embedder needs no lock on them: its prefixes are already a floor, and whether the IdP needs `:` is
the operator's call.

**D5 — Logging.** Each refusal writes one `warn` on `TARGET_AUTH` naming the mechanism and the rule
class, for example `auth: refused an oidc credential, rule reserved-prefix (ADR-0121)`. The classes
are `anonymous`, `client-prefix`, `control-character`, `reserved-prefix`, `format-character`, `colon`
and `whitespace`; the last two also name `RESTACT_EXTERNAL_SUBJECT_ALLOW`. The line never holds the
subject, the matched prefix or a token byte. It replaces today's D8 line for `anonymous` and `client:` refusals.

At boot one `info` line on `TARGET_BOOT` lists the reserved prefixes (operator configuration, not a
secret) and which character rules are on, or says the external rules are inactive when neither OIDC
nor the trusted header is configured. Not a warning: an embedder reserves its prefixes on every
posture.

**D6 — No feature token, no discovery field, no conformance check.** This is deployment auth config,
like the rest of ADR-0026. A conformance check could not know a server's prefixes, and advertising
them would hand out the namespace map.

**D7 — Control characters are refused on HS256 too.** The host refuses a control character in the
subject on HS256 as well. The reason is store parity, not #325: a NUL subject behaves differently on
PostgreSQL than on Mem and Fs, and NUL is the separator of the idempotency and `ck_owner` keys. No
minting code has a reason to emit one. This is the only new rule HS256 subjects see; Chris approved
it with the rest on 2026-10-18 (Rulings).

## Alternatives considered

- **Prefix list only** (the approved shape alone). Closes #325 for `agent:`. As the only rule it
  depends on the embedder listing every namespace it mints; a missed or later namespace fails open
  without any sign. It stays as the floor (D3).
- **Character denylist only** (`:` refused, nothing configurable). Simple, and covers unlisted
  namespaces. It cannot reserve a namespace without `:`, and once an operator has to admit a colon
  IdP nothing is left: the embedder's namespace is open again. It stays as the default layer (D4).
- **Namespace every external subject** (`oidc:<sub>`, or `<iss>#<sub>`). Ends overlap for good, but
  every OIDC and proxy principal changes, and with it every `sub:` policy, `$owner`, `prop:` value and
  stackumi's subject pattern. The new prefix is one more namespace to reserve against HS256. Too large
  for this fix; a later ADR can still do it.
- **Rewrite only a refused subject** (escape or replace the `:`). A silent identity change: the user
  becomes a principal neither they nor the operator named.
- **Downgrade a refused subject to anonymous everywhere.** Contradicts ADR-0026's fail-closed OIDC
  rule and lets a public action run as if the request were unauthenticated. Custom routes already do
  this for every failed credential today; restact#419 ends that (D2).
- **Answer `401` on custom routes for a refused subject only.** Keeps D2's `401` everywhere, but a
  forged token there still runs as anonymous, so the different answer would reveal a reservation.
- **A per-prefix source map** (`agent:=hs256`, `wf:=oidc`). More general. Today there are two kinds of
  source, the host's own secret and everything external, so the map adds grammar without a use. It can
  be added later without changing D3.
- **A distinct detail or `restact_code` for the character rules.** Would help a confused user, but
  splits the refusal shapes, and a new code needs a registry entry in the draft. The log names the
  class.
- **Refuse `,` as well.** A comma only matters when an operator names the subject in the
  comma-separated admin and reown lists, where it cannot be written. That is an inconvenience, not an
  escalation, and no IdP in the table issues one.

## Consequences

- `host/src/lib.rs`: `reserve_subject` takes the mechanism and the rules; `reserved_subject_refused`
  becomes a classifier returning the refusal class. `AppState` holds the parsed rules. `serve()` parses
  both variables and merges the builder's entries; a parse error is boot-fatal. `HostBuilder` gains
  `reserve_subject_prefix`. The parsers live in `auth.rs` next to `TrustedHeaders`, as pure functions.
- In-process and process isolation behave the same because only the parent authenticates. The refusal
  happens before any store access, so Mem, Fs and PostgreSQL behave the same, and D7 removes one
  existing divergence between them.
- A deployment whose IdP issues colon subjects gets `401` for every such user until it sets
  `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`. The boot line and the per-request warning name the variable.
- ADR-0026's "flat subject namespace" trade-off is partly enforced in code from here on: reserved
  namespaces and colon- or whitespace-bearing subjects are closed to external sources. Plain
  overlapping names (`alice` from both OIDC and HS256) still rely on the deployment rule. ADR-0052 §3
  lists four `HostBuilder` methods.
- `admin_reown.rs` keeps refusing a `to` of `anonymous` or `client:…` and nothing else: re-owning to
  an `agent:` subject is a legitimate operator act, since the agent authenticates over HS256.
- Standard impact: none. The draft names subjects only in the `client:` reservation (ADR-0109 D8) and
  in saying the anonymous principal has no `sub`; it specifies no authentication mechanism and no
  subject syntax. An informative Security Considerations note about mixing identity sources could be
  offered to restact-specs later; this ADR does not need it.
- Docs (docs-keeper, at implementation): `docs/configuration.md` §"Authentication & authorization"
  gets two rows, D7 in the `RESTACT_JWT_SECRET` row, the "One identity source per subject namespace"
  note rewritten around D3 and D4 with the colon issuers listed, and a line in the trusted-header
  caveat. The two variables go into the restact-builder `config-cheatsheet.md` (re-bless with
  `./plugins/tools/sync-vendored.sh --update-lock`). The root `CLAUDE.md` postures list gains a bullet
  for D4. ADR-0026 and ADR-0052 get amendment notes when the implementation lands, not before.

### Downstream: stackumi

stackumi is the embedder behind #325. Before it relies on the reservation it confirms, in
stackumi/stackumi#688:

1. Every `agent:` subject reaches restactd as an HS256 bearer: the `/demo/token` mint
   (`src/demo_users.rs`, `mint_with_roles`), the sidecar's bearer (`agent/src/agentBearer.ts`, through
   the hop-gated `/demo/token`), every seeding script, and the agent's `actor_token` in the delegation
   exchange.
2. No posture forwards an `agent:` subject through `RESTACT_TRUSTED_IDENTITY_HEADER` or gets one from
   a `RESTACT_OIDC_*` IdP.
3. Brokered OIDC (stackumi ADR-0041, `src/oidc_broker.rs`) needs no allowance: the broker verifies
   the IdP token and mints HS256 for an allowlisted id, and `id_is_valid` (`^[A-Za-z0-9_-]{1,64}$`)
   cannot produce `agent:`. It already refuses to start beside `RESTACT_OIDC_*` or the trusted
   header. A brokered agent, if ever added, would be minted over HS256, which D1 exempts.
4. Under direct OIDC (stackumi ADR-0025, `src/oidc_config.rs`), which claim it maps, and whether its
   IdPs issue `:` or whitespace. Casdoor's `sub` is a UUID and passes. tsidp issues `userid:<n>` and
   would need `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon` if it were ever used directly instead of through
   the broker.
5. After bumping its restactd pin, it calls `.reserve_subject_prefix("agent:")` on the `HostBuilder`
   in `main.rs` on every posture. The colon default already refuses `agent:` from external sources;
   the prefix is what still holds if an operator sets `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`.
6. stackumi ADR-0023 decision 2 ("agent impersonation impossible") cites this reservation as the
   mechanism.

If item 2 finds a legitimate external path for `agent:` subjects, stackumi moves that path to HS256.
This ADR deliberately has no per-prefix exception for an external source.

## Test plan

New unit file `host/src/reserved_external_subject_tests.rs`, tests prefixed `rxs_`. Its helpers come
from `sec_principal_tests.rs` (the `Cfg { oidc: Option<String> }` with `build`, `stock`,
`trusted_x_user`, `assert_probe_refused`, `assert_probe_served`, and `OidcKey`, a runtime ES256 key
with `token(sub)`), moved into a shared `pub(crate)` test-support module. `Cfg` gains
`reserved_prefixes` and `external_allow`, fed through the real parsers. Each test runs on every
`grants_tests::backends()` store. "Refused" is `assert_probe_refused` (three `401`s); "served" is
`assert_probe_served` with provenance `created.subject` equal to the subject.

| Test | Setup | Expect |
|---|---|---|
| `rxs_oidc_reserved_prefix_is_refused` | prefix `agent:`, allow `colon` | OIDC `agent:ws:slug` refused |
| `rxs_oidc_colon_refused_by_default` | no prefix, no allow | OIDC `agent:ws:slug` refused |
| `rxs_trusted_header_reserved_prefix_is_refused` | prefix `agent:`, allow `colon` | header `agent:ws:slug` and `  agent:ws:slug  ` refused |
| `rxs_hs256_reserved_prefix_is_served` | prefix `agent:` | HS256 `agent:ws:slug` served |
| `rxs_hs256_served_beside_oidc` | OIDC on, prefix `agent:` | HS256 `agent:ws:slug` on the OIDC header served (benign fall-through; stackumi's direct-OIDC posture) |
| `rxs_sub_token_reserved_prefix_is_served` | prefix `agent:` | HS256 `agent:ws:slug` creates an object, then a (read-only) sub-token it mints `GET`s it: `200` |
| `rxs_mcp_facet_reserved_prefix` | prefix `agent:`, OIDC on | `POST /mcp` `tools/call list_verbs`: OIDC `agent:ws:slug` gives `isError: true`, `restact_code` `unauthorized`; HS256 `agent:ws:slug` succeeds |
| `rxs_exchange_actor_token_reserved_prefix` | grant whose actor is `agent:ws:slug`, set up as in `d8cs_exchange_actor_token_with_client_subject_is_refused` | OIDC actor_token: `401`, body equal to `invalid_grant`'s; HS256 actor_token: `200` with a token |
| `rxs_colon_allow_admits_workload_subject` | none, then allow `colon` | OIDC `repo:o/r:ref:refs/heads/main` refused, then served |
| `rxs_colon_allow_keeps_reserved_prefixes` | prefix `agent:`, allow `colon` | OIDC `agent:ws:slug` refused; OIDC `repo:o/r:x` served |
| `rxs_whitespace_refused_by_default` | none, then allow `whitespace` | OIDC and header `alice smith` refused, then served |
| `rxs_control_characters_always_refused` | allow `colon,whitespace` | OIDC `al\u0000ice`, `al\nice`, `al\tice`, `al\u007fice`, `al\u0085ice` refused |
| `rxs_trusted_header_tab_is_refused` | allow `whitespace` | header `alice\tsmith` refused (the one control a header can carry) |
| `rxs_hs256_control_character_is_refused` | none | HS256 `al\u0000ice` refused, body `invalid bearer token: signature mismatch` |
| `rxs_format_characters_always_refused` | allow `colon,whitespace` | OIDC `al\u200Bice`, `al\u200Dice`, `al\u202Eice`, `\uFEFFalice`, `al\u00ADice`, `al\u{E0041}ice` refused |
| `rxs_fullwidth_colon_follows_the_colon_rule` | none, then allow `colon` | OIDC `agent\uFF1Aws\uFF1Aslug` and `repo\uFF1Ax` refused, then served |
| `rxs_hs256_keeps_only_the_control_rule` | prefix `agent:` | HS256 `al\u200Bice`, `agent\uFF1Ax` and `alice smith` served; `al\u0000ice` refused |
| `rxs_prefix_match_is_exact_and_case_sensitive` | prefix `agent:`, allow `colon` | OIDC `Agent:ws`, `agent`, `xagent:ws` served; `agent:` refused |
| `rxs_refusal_bodies_are_byte_identical` | prefix `agent:` | OIDC prefix, colon and whitespace refusals equal each other and the OIDC damaged-signature `401`; header refusals equal `the credential is not accepted`; no body contains `reserved`, `prefix`, `colon`, `whitespace`, `agent` or the subject |
| `rxs_refused_write_creates_nothing` | prefix `agent:` | `PUT /v1/x` as OIDC `agent:ws:slug` is `401`; a later HS256 `GET /v1/x` is `404` |
| `rxs_external_rules_hold_outside_the_router_task_local` | prefix `agent:` | authenticate with no delegation task-local: OIDC `agent:ws:slug` refused |
| `rxs_delegation_off_client_subject` | delegation off | OIDC `client:x` refused (colon default); HS256 `client:x` served; with allow `colon`, OIDC `client:x` served |
| `rxs_builtin_reservations_unchanged` | allow `colon,whitespace` | `anonymous` refused on every path; HS256 `client:x` refused with delegation live |
| `rxs_refusal_log_names_class_not_subject` | prefix `agent:` | capture the dispatcher as `admin_reown.rs` and `sub_tokens.rs` tests do (the warn fires on the request task after the OIDC join); exactly one `TARGET_AUTH` warn containing `oidc` and `reserved-prefix`, not containing `agent:` or `slug` |
| `rxs_character_refusal_log_names_the_opt_out` | none | OIDC `repo:o/r:x` refused; its warn contains `colon` and `RESTACT_EXTERNAL_SUBJECT_ALLOW`, not `repo:` |
| `rxs_format_refusal_log_names_no_opt_out` | none | OIDC `al\u200Bice` refused; its warn contains `format-character` and not `RESTACT_EXTERNAL_SUBJECT_ALLOW` |
| `rxs_boot_line_states_the_rules` | the pure boot-line formatter | external source, prefix `agent:`: names `agent:` and both character rules as on; allow `colon`: colon shown relaxed; no external source: says inactive |

Parser tests in `auth.rs`:

- `rxs_parse_prefixes`: `agent:, svc-` gives `agent:` and `svc-`; unset, `""` and `" , "` give none;
  `agent :x` and `ag\u0001ent:` are errors whose message names the entry.
- `rxs_parse_allow`: `colon`, `whitespace`, `colon,whitespace` and ` colon , whitespace ` parse;
  `colons`, `control`, `format`, `prefix` and `*` are errors naming the token; blank relaxes nothing.
- `rxs_builder_and_env_union`: builder `agent:` plus env `svc-` refuses both; a builder entry of `""`
  or `a b` is a boot error. The test calls the pure merge function `serve()` uses, without booting.

`scripts/auth-test.sh`, new phase "Reserved external subjects (ADR-0121)" after the trusted-header
phase, host started with `RESTACT_JWT_SECRET`, `RESTACT_TRUSTED_IDENTITY_HEADER=X-Forwarded-User` and
`RESTACT_RESERVED_SUBJECT_PREFIXES=agent:`. Its log has one boot line naming `agent:` and both
character rules. `PUT /v1/rxs/x` with `X-Forwarded-User` set to `agent:ws:slug`, `repo:o/r:x` or
`alice smith` is `401`; `PUT /v1/rxs/alice` as `alice` succeeds. `PUT /v1/rxs/agent` with bearer
`$(mint agent:ws:slug)` succeeds and its `?meta=provenance` shows `agent:ws:slug`. Restarted with
`RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`, `PUT /v1/rxs/repo` as `repo:o/r:x` succeeds and
`agent:ws:slug` is still `401`. The first block runs again under `RESTACT_ISOLATION=process`.
`RESTACT_RESERVED_SUBJECT_PREFIXES='agent :'` and `RESTACT_EXTERNAL_SUBJECT_ALLOW=colons` each stop
the host at boot with a `fatal:` line naming the entry.

`scripts/oidc-test.sh`: four tokens join the node matrix through `base(sub)`: `AGENT`
(`agent:ws:slug`), `COLON` (`repo:o/r:ref:refs/heads/main`), `SPACE` (`alice smith`) and `ZWSP`
(`al\u200Bice`). With
`RESTACT_RESERVED_SUBJECT_PREFIXES=agent:`, each gets `401` on `who:me` and on a `PUT`, and `VALID`
still works. After a restart with `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`, `who:me` with `COLON`
returns `repo:o/r:ref:refs/heads/main`, while `AGENT`, `SPACE` and `ZWSP` are still `401`. A last restart adds
`RESTACT_JWT_SECRET`, and an HS256 `agent:ws:slug` token minted in the node block is served on the
same header.

Existing tests the new defaults change. `mk_state` (`http_tests.rs`) gets the shipped default (no
prefixes; `:` and whitespace refused); it configures no external source, so the rules only bite where
a fixture adds one, and such a fixture opts out explicitly:

- `delegation_client_subject_tests.rs`: its `Cfg` gains `external_allow`. The trusted-header and OIDC
  legs of `d8cs_trusted_header_client_subject_is_refused`, `d8cs_oidc_client_subject_is_refused` and
  `d8cs_refusal_body_is_byte_identical_to_the_forged_credential_401` set it to `colon`, so a pass
  still proves D8 rather than the colon rule. So do `d8cs_delegation_off_does_not_reserve_the_prefix` and
  `d8cs_without_a_signing_secret_does_not_reserve_the_prefix`, which expect a trusted-header
  `client:abc123` to get `204`.
- `host/tests/adr0100_b6_c7a_secrets_bootstrap.rs` (header `mallory principal=root outcome=ok`,
  expects `204`) and `host/tests/adr0100_b6_sec_log_hygiene.rs` (registrant `owner c7s`, expects
  `201`) start their hosts with `RESTACT_EXTERNAL_SUBJECT_ALLOW=whitespace`: the space is the point.
- `host/tests/adr0100_guestlog_accesslog.rs` `adr0100_d10_access_log_escapes_newline_in_subject`
  accepts `401` among its outcomes, and under D7 an HS256 `bob\nforged-subject-line` is always `401`,
  so it would check nothing. It asserts `401` exactly and keeps its no-forged-line check. No
  authentication path admits a newline subject after D7; subject escaping stays covered by the
  `egress::escape_field` unit tests.

Any other fixture the defaults turn red opts out the same way and is named in the PR. Still green
unchanged: `sp276_*`, `scripts/conformance-test.sh` on both backends, `scripts/spike-smoke.sh`.

## Task briefs

1. **test-engineer** (worktree off main): the unit file, parser tests, script phases and existing-test
   opt-outs above. A
   symbol that does not exist yet (the parsers, the `Cfg` fields, `reserve_subject_prefix`) gets an
   inert stub that keeps today's behaviour, so the new tests fail on assertions, not compilation.
2. **host-engineer** (same branch): D1 to D7 in `lib.rs`, `auth.rs` and `app_state.rs`; make step 1
   green without weakening it; run `cargo test --workspace`, the PostgreSQL leg, `auth-test.sh`,
   `oidc-test.sh` and `conformance-test.sh`. One dispatch.
3. **code-reviewer**: the diff against this ADR and the D8 invariants (identical bodies, no subject in
   logs, fail closed outside the task-local).
4. **docs-keeper**: the Docs bullet under Consequences, the ADR-0026 and ADR-0052 notes,
   `make adr-check`, `make plugins-check`.
5. **stackumi** (stackumi/stackumi#688, blocked by the release carrying step 2): Downstream.

## Channel reach

- **HTTP API:** every `/v1` route (data plane, management, invocation, sub-tokens, grants, the
  exchange) answers `401`. A custom route runs a refused caller as anonymous until restact#419 (D2).
  A handler that reads identity from `RouteContext.headers` itself is outside the check: no public API hands a handler the
  host-resolved principal (`RouteContext.principal` is `pub(crate)`, read only by `mediated_call`), so
  such a handler has to apply the same rules itself.
- **restact-mcp bridge (`mcp/`):** forwards the caller's bearer, so it sees an ordinary `401`. No change.
- **Remote `/mcp` facet:** D2.
- **`plugins/` skills:** the config cheat-sheet gains the two variables; the client scripts are
  unchanged.
- **stackumi (embedder):** Downstream, above.

## Residual risk

- An HS256 secret holder can mint any subject, by design (ADR-0017); the secret guards the namespace.
- Nothing is retroactive. Objects owned, grants made and sub-tokens minted by an external principal
  before a prefix was reserved keep working until revoked, re-owned or expired. Schedules,
  subscriptions, lifecycle hooks and `runs_as=owner` verbs it registered keep firing under its subject
  through `registrant_principal` (`wasm_exec.rs`). An operator who adds a prefix to a live deployment
  audits `$owner` values, grants and registrations in that namespace.
- Under `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`, an unreserved namespace is open to external subjects,
  as today, and `аgent:x` with a Cyrillic `а`, or `agent：x` with U+FF1A, passes the prefix check. It
  matches no `sub:agent:…` grant and owns nothing of the agent's (bytes compare), but a UI may draw
  it as an agent.
- Colon look-alikes other than U+FF1A (`∶` U+2236, `﹕` U+FE55, `꞉` U+A789) pass even the default
  rules; the ruling covers U+FF1A only.
- Overlap of plain names (`alice` from OIDC and HS256) still rests on ADR-0026's deployment rule.
- A user stopped by a character rule sees a bare `401`; only the operator log says why. That
  includes the rare email with a quoted local part (`"a:b"@example.com`).
- A proxy that forwards machine identities in a reserved namespace has to move those callers to
  HS256, or the embedder cannot reserve that namespace.
- One warning per refused request, as with the existing OIDC rejection line; no rate limit is added.
- Custom routes run a refused caller as anonymous until restact#419 lands (D2).

## Rulings

Chris, 2026-10-18, on PR #409:

1. The combined rule: the reserved-prefix floor (D3) plus the default refusal of `:` (D4).
2. Interior whitespace is refused by default (D4).
3. Control characters are refused on HS256 too (D7).
4. restact#325 stays the restactd implementation issue; the stackumi side is stackumi/stackumi#688.
5. External subjects refuse format characters (Cf) and U+FF1A by default; U+FF1A follows the colon
   rule (D1, D4). This ADR gives Cf no opt-out, as above.
6. Custom routes will answer `401` for a credential that is sent but fails: restact#419, later work
   that amends ADR-0094 A1 (D2).

## References

restact#325, restact#276, restact#419, PR #409, stackumi/stackumi#688; ADR-0017, ADR-0026, ADR-0052 §3, ADR-0092,
ADR-0094 (A1), ADR-0109 (D4, D8, D12); stackumi ADR-0023, ADR-0025, ADR-0041. Issuer sources: GitHub
Actions OIDC subject claim docs; GitLab CI ID token docs; Kubernetes `serviceaccount.MakeUsername`;
Keycloak `StorageId`; Tailscale `tailcfg.UserID.String`, tsidp `server/token.go`; Casdoor
`object/token_jwt.go`; SPIFFE JWT-SVID; Auth0 user ID format; Microsoft Entra ID token claims.
