---
name: restact-auth-tokens
description: Authenticate to a REST:ACT (restact) server. Use when a restact request returns 401/403, when you need a bearer token, when minting HS256 JWTs with roles/groups/scope claims (`restactd token mint`), or when reasoning about restact policy matchers (public, owner, sub:, role:, group:, scope:, claim:) and OIDC-verified servers.
---

# REST:ACT auth & tokens

> **Prefer the bundled MCP tools when available.** This plugin ships the
> `restact` MCP server (the `restact mcp` bridge, launched via `.mcp.json`) — it
> forwards a bearer end to end (`RESTACT_MCP_BEARER` in the MCP server's
> environment, or a caller-supplied `Authorization` header over the
> Streamable HTTP transport), so `mcp__restact__*` tool calls run as whatever
> subject you configure without hand-minting curl headers. The HTTP workflow
> below (mint, then `Authorization: Bearer`) is the fallback for Codex/Cursor
> and other MCP-less environments. To inspect who may do what without curl,
> use `mcp__restact__get_verb` (a verb's owner and read/execute/write) and
> `mcp__restact__get_policy` (an object's policy, `raw: true` for the stored
> one; needs the host's `object-policy-read` feature) and
> `mcp__restact__get_provenance` (who last changed an object and when, with the
> delegated `actor` when a session acted on someone's behalf) and
> `mcp__restact__get_access` (what the caller itself may do with an object; needs
> `object-access-read`) and
> `mcp__restact__get_verb_access` (whether the caller may read and run a verb path,
> and which definition it runs; needs `verb-access-read`); `set_verb_policy`
> changes a verb's policy (never its owner).

> **Iron rule: discover first.** Fetch `GET <base>/.well-known/restact` and gate
> on `service.features` (e.g. `caller-groups`, `prop-matchers`). Auth *mode* is
> deployment config and is NOT in discovery — probe for it
> (`references/auth-modes.md`).

> **The URL you are given is a base URL** and may carry a path. Append paths to
> it as text, follow `Location` and other URI references by resolving them
> against the request URL, and never try the origin's root
> (`restact-http-basics` has the rule).

> **Then read the OpenAPI document, before any manual probing.**
> `service.openapi` → `GET /openapi.json` (over MCP, a resource) — a verb's
> `x-restact-verb` descriptor there may carry a policy shape the discovery
> listing doesn't spell out. Auth *mode* itself still isn't
> in either document; keep probing per `references/auth-modes.md`.

## When you need a token

- A server with **no auth configured** (typical local dev) is anonymous-open:
  everything works untokened.
- Once auth is configured, **reads and public action invokes stay open**, but
  any *mutation* (deploying verbs, `:verb/code|policy|props` writes, data-plane
  `PUT`/`PATCH`/`DELETE`) is `401` for anonymous callers.
- Pass tokens as `Authorization: Bearer <jwt>`. The `restact` CLI reads the token from
  the `RESTACT_TOKEN` env var (never from an argument).
- The recommended setup for an agent is a grant, which gives it less authority than the user. The user
  creates it in their own terminal with `restact grant create AGENT` (read-only unless `--write`); the agent never
  runs `restact grant` commands. A shell confined away from `~/.config/restact` cannot run `--context AGENT` commands,
  so the agent works through the bridge's tools: `restact --context AGENT mcp`, or the bundled bridge launched with
  `RESTACT_CONTEXT=AGENT`. The bridge exchanges the grant for a 15-minute token itself. `RESTACT_TOKEN` or
  `RESTACT_MCP_BEARER` on a grant context is refused. A `403` `delegation-bound` on a deploy or a write means the
  grant is read-only: ask the user to run `restact grant set AGENT --write`. The grant narrows the agent only if its
  shell cannot read the user's own token (`~/.config/restact`); the harness settings that block that read are in
  [Keep your own token away from the agent](https://github.com/restact/restactd/blob/main/docs/guides/ai-agents.md#keep-your-own-token-away-from-the-agent).

## Minting an HS256 token (dev / self-hosted servers)

Only possible when you know the server's shared secret (`RESTACT_JWT_SECRET`).
`restactd token mint` reads it from that environment variable (never from an
argument) and prints the token alone. It ships with the `restactd` host; install
it with `cargo install --locked --rev d5850fd82d5e44fb9cea9eb4853ab5aaccd733d1 --git https://github.com/restact/restactd restactd`.

```sh
export RESTACT_JWT_SECRET="<the host's secret>"   # the same value the host runs with; `openssl rand -base64 48` makes one
restactd token mint --sub alice                       # plain user
restactd token mint --sub wizard --role admin         # role:admin
restactd token mint --sub b1 --group builders --scope write:docs \
    --claim dept=eng --ttl 1d                         # --ttl: a number and s, m, h or d (default 1h, max 7d unless the server raises it)
export RESTACT_TOKEN="$(restactd token mint --sub alice)"   # the restact CLI sends it to a server you chose (RESTACT_URL, --url or a context), never to the built-in 127.0.0.1:8080
```

Claim → matcher mapping (details in `references/policy-matchers.md`):

| You mint | The server matches |
|---|---|
| `--sub alice` | `sub:alice`, `owner` (of things alice created) |
| `--role admin` | `role:admin` |
| `--group builders` | `group:builders` (feature `caller-groups`) |
| `--scope write:docs` | `scope:write:docs` |
| `--claim dept=eng` | `claim:dept=eng` |

The secret must match the server's **exactly** — a mismatch is a silent `401`,
not a distinct error. For OIDC or proxy-fronted servers you cannot mint:
`references/auth-modes.md` covers getting real credentials and detecting which
mode a server runs.

## 401 vs 403 decision tree

1. **`401`, no token sent** → the server has auth; get/mint a token.
2. **`401` with your token** → the token itself is rejected: wrong secret,
   expired (`exp`), wrong audience/issuer (OIDC), or the server only trusts a
   proxy header. Re-mint; verify you're talking to the right server. If a fresh
   token for the same subject also fails, the operator may refuse that subject
   (`restactd subject list`): ask them, a new token does not help.
3. **`403` with your token** → authenticated but denied by policy: you're not
   the `owner`, or lack the role/group/scope the matcher demands. Inspect
   `GET /act/<obj>:<verb>/policy` (shows the owner), or
   `GET /act/<obj>?meta=policy` for object data. Fix by using the owning
   identity, or having the owner widen the policy.
4. `403` with `restact_code: disallowed-import` or `not-declared` (an undeclared call)
   is not an auth problem — see the `restact-publish-verbs` skill.

## Setting policies

Verb: `PUT /act/<obj>:<verb>/policy` with `{"execute":["role:editor"]}` → `204`.
Object data: `PUT /act/<obj>` with `{"$policy":{"read":["public"],"write":["owner","group:x"]}}`.
Full semantics, defaults, `prop:` matchers, and `runs_as=owner` implications:
`references/policy-matchers.md`.

## Related skills

- `restact-http-basics` — discovery, invocation, error triage (start there)
- `restact-publish-verbs` — deploys are mutations: token required once auth is on
- `restact-data-plane` — `$policy`/`$owner` on objects, first-writer-owns
