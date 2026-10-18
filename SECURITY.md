# Security policy

restactd runs untrusted code in a sandbox, so security reports are welcome and taken seriously.

## Report a vulnerability

Report privately through GitHub. Open the repository's **Security** tab and choose **Report a vulnerability**, or go straight to <https://github.com/stackumi/restactd/security/advisories/new>.

Please do not open a public issue or pull request for a vulnerability, and do not post details anywhere public until a fix is available.

### What to include

- The affected component and the commit you tested (`git rev-parse HEAD`).
- What you expected and what happened instead, and why you think it is a security problem.
- Steps to reproduce: the configuration (environment variables), the requests you sent and, for sandbox or capability issues, the verb source or component.
- The impact as you understand it: what an attacker needs to start with and what they gain.
- Any suggested fix, if you have one.

A minimal reproduction is the most useful thing you can send.

## What to expect

We acknowledge a report within 5 working days. After that we confirm whether we can reproduce it, tell you how we plan to handle it, and keep you updated until it is resolved. We credit reporters in the advisory unless you ask us not to. This is a volunteer-run, pre-1.0 project, so we cannot promise a fix timeline, and we offer no bug bounty.

## Scope

In scope:

- The restactd host (`host/`): the HTTP surface, authentication and authorization, the sandbox and capability confinement, resource metering, the stores and process isolation.
- The trusted runner components for the JavaScript and Python tiers (`examples/js-runner/`, `examples/py-runner/`).
- verbsmith, the MCP bridge (`mcp/`).
- The Rust SDK (`sdk/`) and the agent plugins (`plugins/`).

Out of scope:

- Findings that need an operator to misconfigure the host in a way the documentation warns against, such as exposing a host with no authentication, or trusting an identity header from clients that can reach restactd directly. The [production checklist](docs/operate/production.md) lists these.
- Denial of service by a caller who is within their granted quota.
- Vulnerabilities in third-party dependencies with no demonstrated effect on restactd; report those upstream.

## Supported versions

restactd has not reached 1.0 and has no release series yet. Only the `main` branch is supported; fixes land there.

## Further reading

The [security model](docs/architecture/security-model.md) describes what the host enforces and how.
