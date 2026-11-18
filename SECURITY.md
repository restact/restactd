# Security policy

restactd runs untrusted code in a sandbox, so security reports are welcome and taken seriously.

## Report a vulnerability

Report privately through GitHub. Open the repository's **Security** tab and choose **Report a vulnerability**, or go straight to <https://github.com/stackumi/restactd/security/advisories/new>.

If you cannot use GitHub private reporting, email <security@restact.org> instead. GitHub is preferred because the report, the discussion and the fix stay in one private advisory.

Please do not open a public issue or pull request for a vulnerability, and do not post details anywhere public until a fix is available.

### What to include

- The affected component and the release or commit you tested (`git rev-parse HEAD`).
- What you expected and what happened instead, and why you think it is a security problem.
- Steps to reproduce: the configuration (environment variables), the requests you sent and, for sandbox or capability issues, the verb source or component.
- The impact as you understand it: what an attacker needs to start with and what they gain.
- Any suggested fix, if you have one.

A minimal reproduction is the most useful thing you can send.

## What to expect

These are targets, not promises. We aim to acknowledge a report within 3 working days, to say whether we can reproduce it within 10 working days, and to ship a fix or a mitigation for a confirmed issue within 90 days. We will keep you updated until it is resolved, and credit you in the advisory if you want that. restactd is pre-1.0 and has no bug bounty.

No third party has audited restactd yet. The [security model](docs/architecture/security-model.md) describes the intended guarantees; treat them as claims that still need outside review.

## Automated and LLM-generated reports

A report produced by a scanner or a language model is welcome only if a person has read it and reproduced the problem against a current build. Include the reproduction. Automated reports that are unverified, or that describe a weakness without showing it, will be closed without a reply.

## Scope

In scope:

- The restactd host (`host/`): the HTTP surface, authentication and authorization, the sandbox and capability confinement, resource metering, the stores and process isolation.
- The trusted runner components for the JavaScript and Python tiers (`examples/js-runner/`, `examples/py-runner/`).
- The `restact` client and its `restact mcp` bridge (`cli/`).
- The confinement claims of the WIT contract (`wit/`) and the security claims in the REST:ACT specification ([stackumi/restact](https://github.com/stackumi/restact)).
- The Rust SDK (`sdk/`) and the agent plugins (`plugins/`).

Out of scope:

- Findings that need an operator to misconfigure the host in a way the documentation warns against, such as exposing a host with no authentication, or trusting an identity header from clients that can reach restactd directly. The [production checklist](docs/operate/production.md) lists these.
- Demo content (`examples/demo/` and the seeded documentation objects).
- Denial of service by a caller who is within their granted quota.
- Vulnerabilities in third-party dependencies with no demonstrated effect on restactd; report those upstream.

## Known limitations

These are accepted or low-impact, and need no report:

- The owner of a collection root controls the lifecycle hooks that fire on objects later created beneath it, and the first writer of an object owns it. Seed collection roots with an operator credential before users can reach the host. Multi-tenant hosts should also set `RESTACT_GOVERNED_CREATION=1` (which requires `RESTACT_POLICY_INHERITANCE=1`) and use governed anchors; see [Who may define a verb where](docs/configuration.md#who-may-define-a-verb-where).
- Process isolation is not a privilege boundary: a worker runs as the server's user and opens the same store. It starts from an empty environment and receives only the store settings (the data directory, or the database URL and its connection settings), the logging and TLS-root settings, the engine switches and limits it reads, the demo-native flag, and values the host resolves for it (such as the connector prefix and the secrets mount pattern). The operator's other variables (cloud credentials, the signing secret, OIDC, secrets-backend and egress settings) are not in it; [what process isolation buys](docs/project/limits.md#what-process-isolation-buys) lists what it still shares.
- The `rsa` crate carries advisory RUSTSEC-2023-0071 (Marvin). restactd only verifies signatures with it, and the fix is blocked upstream.
- Under `RESTACT_ISOLATION=process` a worker runs as the server's user. The serving process and every worker are non-dumpable on Linux, so a worker that escapes its sandbox cannot read the parent's environment or memory, or a sibling worker's request and reply descriptors (apart from a short window before a new worker marks itself). Each worker also confines itself with a Landlock domain and a seccomp socket filter (`RESTACT_WORKER_CONFINEMENT`, `required` by default, so a host without Landlock refuses to start). The domain limits it to the store directory, the compile cache and the system library paths, so it cannot read the server user's other files; on PostgreSQL it still holds the database URL and reaches UDP and the database port on any address, and below Landlock ABI 4 all TCP. See [Limits](docs/project/limits.md#what-process-isolation-buys).
- `RESTACT_TRUSTED_IDENTITY_HEADER` is unsigned. It is safe only when restactd is reachable solely through the proxy that sets it.

## Supported versions

restactd is pre-1.0. Only the latest release receives security fixes; until the first release is tagged, that means the `main` branch.

## Further reading

The [security model](docs/architecture/security-model.md) describes what the host enforces and how.
