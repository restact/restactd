# restact-client

Agent skills for **using a live REST/ACT server** over HTTP — no checkout of
the rest_act repo required, just a server URL (and a credential, if the server
has auth configured).

Give your agent a base URL and a task ("publish a JS verb to
http://localhost:8080 that counts words"); the skills handle the rest —
discovery-first, feature-gated, with the curl sharp edges scripted away.

| Skill | Covers |
|---|---|
| `restact-http-basics` | **Start here.** Discovery (`/.well-known/restact`), addressing, invoking functions/actions, RFC 9457 error triage. Scripts: `discover.sh`, `invoke.sh`, `verify-discovery.sh` |
| `restact-auth-tokens` | Bearer auth, minting HS256 JWTs (`mint-hs256-token.sh`), 401/403 triage, policy matchers |
| `restact-publish-verbs` | Deploying JS/Python/wasm verbs (`deploy-verb.sh`), the script-verb contract, verb code/policy/meta management, templates |
| `restact-data-plane` | Object data CRUD, `$policy`/`$owner`, binary values, listing/query, SSE streams |
| `restact-schedules-events` | Async operations (`watch-operation.sh`), Idempotency-Key, schedules, subscriptions |

Skills follow one discipline: **fetch the discovery document first and gate on
advertised features** — they work against any compliant REST/ACT server, not
just the reference host.

Install (Claude Code): `/plugin install restact-client@restact` after adding
the marketplace. Codex CLI / Cursor: `../install-skills.sh --plugin
restact-client` from a checkout — see [`../README.md`](../README.md).

Building a REST/ACT *system* (embedding the host, authoring Rust verbs,
conformance validation)? That's the sibling **restact-builder** plugin.
