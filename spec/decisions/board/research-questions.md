# Board research questions: ADR-0118 (consolidated)

The questions from the six Phase-1 position papers, deduplicated and attributed. Three researcher
dispatches each take one section.

**Already settled (repo-verified by two members, not re-asked):**
- On the stock `postgres:16` image (`en_US.utf8`), `object_path >= 'X/' AND object_path < 'X0'`
  misses descendants and uses the primary key. Escaped `LIKE` (`like_prefix`, `pg/store.rs:74`),
  `~>=~`/`~<~` and `COLLATE "C"` find every descendant (engineer F1, security F1).
- The host advertises `object-binding` unconditionally (`discovery.rs:96`).

## Section A: PostgreSQL semantics → `research-memo-A.md`
A1 (architect 1, engineer 1, restact 1, security 2). Answer from the PostgreSQL docs (cite §11.10
operator classes, §9.7.1, §24.2 collation), and by measurement on `postgres:16` and, if available,
`postgres:17`/`18`, using a throwaway docker container on a free port, never 5432 if it's in use.
Which prefix predicates are bytewise AND served by a `text_pattern_ops` index in a non-C database:
- escaped `LIKE 'X/%'`;
- `~>=~`/`~<~`;
- `COLLATE "C"` range;
- `starts_with()`.

Do bound parameters under a generic plan (sqlx prepared statements; `plan_cache_mode=auto` after 5
executions) keep the index for `LIKE $1` and for `~>=~ $1`? This also affects the existing `query()`.

A2 (security 1, engineer 2). What default collation do the common managed offerings ship: RDS,
Cloud SQL, Azure Flexible Server, Supabase, Neon? Do any default to ICU? Under each, does a
`>=`/`<` prefix range fail open?

A3 (architect 2, restact 4b). Under those collations, does `ORDER BY` on text disagree with byte
order for the characters that appear in paths and routes (`{ } - _ .`, uppercase, digits against
letters)? Specifically: would a PG node order `ws/1/{id}` and `ws/{id}/p` differently from Rust's
byte-order `sort_by` (`store.rs:1558`)?

A4 (security 2, second part). Can a PG 16–18 index on `(owner, path)` (skip scan in 18) answer
"exists a row under the prefix with owner ≠ P" without walking P's rows?

A5 (restact 4a). Reproduce restact#370 with a cargo test in this worktree, as a scratch test you
don't commit: deploy `ws/1/{id}:x` and `ws/{id}/p:x` in both orders, resolve `ws/1/p:x`, and report
which wins in each order.

## Section B: prior art → `research-memo-B.md`
B1 (architect 3, dx 1, restact 2). Same-length overlapping route patterns: which rule do these
apply?
- OpenAPI 3.1 path matching;
- JAX-RS (JSR 370 §3.7.2);
- Spring `PathPattern`;
- matchit/axum;
- Go httprouter, and Go 1.22 `ServeMux` (rejects conflicts at registration);
- Express `path-to-regexp`;
- Rails;
- ASP.NET Core;
- Envoy.

The candidate rules are left-to-right static-before-parameter, a count of literals, or refusing the
overlap at deploy.

B2 (architect 4, engineer 5, security 4). Creating a parent above existing children owned by
others, and anti-squatting in hierarchical namespaces. How do these handle it, and with what
status code or error vocabulary?
- GCS with hierarchical namespace or managed folders;
- ADLS Gen2;
- S3 directory buckets;
- WebDAV (RFC 4918 §9.7.1, RFC 3744 ACL);
- POSIX;
- Firestore rules;
- Zanzibar/SpiceDB;
- Kubernetes HNC;
- npm scopes;
- DNS delegation.

Is "the parent must exist, plus parent-granted creation" the dominant end state?

B3 (dx 2, security 3). Authority bound to a container that outlives it, and re-creation:
- IAM on a deleted then re-created GCS bucket;
- Kubernetes RoleBindings when a namespace is deleted and re-created;
- S3 bucket policies after delete and re-create;
- SpiceDB tuples naming a deleted object;
- ZooKeeper/etcd;
- the GCP resource hierarchy.

Do they cascade, revoke or re-attach? Can a former owner re-create a parent while others' children
remain, and is there a tombstone or former-owner exemption?

B4 (dx 3, restact 5, engineer 5). 409 or 403 for a refusal caused by other resources' state:
- RFC 9110 §15.5.10;
- WebDAV RFC 4918 §9.3.1/§9.7.1/§9.8.5.

How do Google AIP-193 (`ErrorInfo.reason`), GitHub and Stripe word conflicts caused by resources
the caller cannot see, without creating an existence oracle?

B5 (dx 4). One-shot read-only integrity audits in self-hosted servers: boot env var, CLI
subcommand (Vault `operator diagnose`, Mastodon `tootctl`, GitLab `gitlab:check`) or admin
endpoint? How do they avoid running on every cluster node?

B6 (ai-expert 5). Explicit per-request break-glass admin bypasses that need both a privileged
principal and an explicit request signal: S3 Object Lock `x-amz-bypass-governance-retention` plus
`s3:BypassGovernanceRetention`, and Kubernetes impersonation headers. How are they audited?

## Section C: downstream and agents → `research-memo-C.md`
C1 (engineer 3, restact 3). Stackumi, local checkout at `~/code/stackumi`:
- (a) Which principal creates the collection roots (`ws`, `ws/<id>`, …), and when, relative to
  user writes beneath them?
- (b) Is `ws/<wsid>` created by a data-plane PUT or by a verb's bound `object.set`, and is `wsid`
  unpredictable?
- (c) Does any flow, seed or migration create an intermediate (`ws/<id>/pages`, `ws/<id>/tables`)
  or a root AFTER other principals' descendants may exist? Those would start returning 409.

C2 (engineer 4, restact 3c). Do any stackumi or infra deploy configs (stackumi repo, helm chart,
`~/code/stackumi-infra` if present) set `RESTACT_ADMIN_RESET` to `public`/`role:`/`group:`? Do
they set `RESTACT_ADMIN_REOWN`? Does any seed run as either subject?

C3 (ai-expert 1). When an MCP tool result has `isError: true` with both `content` text and
`structuredContent`, what does the model receive in Claude Code, Claude Desktop, Cursor, VS Code
Copilot agent mode and the OpenAI Agents SDK?

C4 (ai-expert 2). What do the MCP spec and its security best-practices documents (current revision)
say about tool-definition integrity (rug pull, tool poisoning, a call reaching different code than
the client approved)? Is there precedent for a client pinning the identity of the code a call
reaches?

C5 (ai-expert 3). Are there documented, non-vendor incidents or research on prompt-injected agents
with write tools creating or modifying resources in a namespace shared with other tenants (e.g.
the 2025 "toxic agent flow" reports against the GitHub MCP server)?

C6 (ai-expert 4). What guidance exists on signalling retryable versus non-retryable tool errors to a
model? Are there independent measurements of agents retry-looping on 409 versus 403? Discount
vendor benchmarks.

C7 (security 5). Can a remote attacker resolve the timing of walking 10^2 to 10^4 extra btree rows
(plus heap fetches) or Fs attr reads over HTTPS in a practical number of trials? Start from Crosby,
Wallach and Riedi, "Opportunities and Limits of Remote Timing Attacks", and later work.
