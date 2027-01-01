<img src="docs/images/restact-wordmark.png" width="320" height="64" alt="REST:ACT">

[![CI](https://github.com/restact/restactd/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/restact/restactd/actions/workflows/ci.yml)
[![Docs](https://github.com/restact/restactd/actions/workflows/docs-site.yml/badge.svg?branch=main)](https://restact.org/docs/)

# restactd

**restactd** is the main reference implementation of [REST:ACT](https://github.com/restact/restact),
an open HTTP protocol for adding programs to web resources. The Rust server
stores data in **objects**, each with its own URL. With permission, you can
attach a small program called a **verb** to an object while the server is
running. Other people and their agents can then call it by URL.

For example, your book club has two weeks until the next meeting. Which books
in the library have 300 pages or fewer? Write a filter yourself or ask an AI
agent to draft it. Review the code, add it to the library and share the
shortlist link.

```http
GET /act/library                       # all the books
GET /act/library:shortlist?input=300    # titles that fit the page limit
```

The first request reads the library. The second runs the filter on the server
and returns just the matching titles. The link still works when someone adds a
book or changes the filter. Anyone with access can use it without an AI assistant.

You decide who can add a verb and what it can do. By default, a verb runs with
the caller's permissions. For enterprise applications, the standalone server
supports OpenID Connect, access rules for individual properties,
per-user quotas and optional process isolation.

This repository also includes the command line client, a Rust SDK for writing
verbs and a conformance suite for testing servers. To start a JavaScript project
or add REST:ACT to an existing JavaScript app, see [restact-js](https://github.com/restact/restact-js).

restactd is [pre-1.0](docs/project/status.md). Its API can change and it
[hasn't had an independent security audit](SECURITY.md).

[Quick start](#quick-start) · [Install](docs/start/install.md) · [Documentation](https://restact.org/docs/) · [Agent plugins](plugins/README.md)

## Quick start

Use a fresh local server. If you unpacked a [server archive](docs/start/install.md#download-a-release),
run `restactd` and skip to [Create the library](#create-the-library). To build from
source, you'll need Git, rustup 1.28 or later, make, curl, a C toolchain and
internet access. The first build takes several minutes.

```sh
git clone https://github.com/restact/restactd
cd restactd
rustup toolchain install
cargo install cargo-component --locked --version 0.21.1
make build-js-runner
cargo run -p restactd
```

Keep this server on your machine. It listens on `127.0.0.1:8080` and stores everything
in memory. With authentication off, anyone who can reach it can change the data and code.

### Create the library

In a second terminal, save three books on an object called `library`. The first
`PUT` returns `201 Created` with an empty body.

```sh
BASE=http://127.0.0.1:8080
curl -sS -i -X PUT "$BASE/act/library" -H 'Content-Type: application/json' \
  --data '{
    "books": [
      {"title":"Dune", "pages":412},
      {"title":"Dune Messiah", "pages":256},
      {"title":"Foundation", "pages":255}
    ]
  }'
```

### Add the shortlist

Send the JavaScript itself in the request body. Each time someone calls this
**function**, `obj.get("books")` reads the current list and `input` supplies the page limit.
Script verbs return JSON by default, so the array of titles needs no extra settings.

```sh
curl -sS -X POST "$BASE/act/modules?verb=library:shortlist&kind=function&lang=text/javascript" \
  --data 'function invoke(input) {
    const limit = Number(input)
    return obj.get("books")
      .filter(book => book.pages <= limit)
      .map(book => book.title)
  }'
```

The server describes the new verb. Now call it.

```sh
curl -sS "$BASE/act/library:shortlist?input=300"
```

```json
["Dune Messiah","Foundation"]
```

Try `input=255` and only *Foundation* makes the cut. Keep both terminals open and
[save the club's pick](docs/start/quickstart.md#save-the-clubs-pick). You'll teach
the shortlist to skip that book without changing the link. If you're done, Ctrl-C
stops the server and clears the library. [Troubleshoot a failed request](docs/start/quickstart.md#troubleshooting).

## A mutable web

Suppose the club decides to skip the book it picked last month. A member with
permission can change the shortlist at its existing URL. Everyone who bookmarked
it gets the new rule the next time they open it.

That's what a **mutable web** means here. A volunteer could add a shift swap to
a roster. A support team could turn a query they run every Friday into a report
on their queue. In each case the people doing the work can change their tools
without waiting for the application team to ship a new version.

## What can an uploaded program do?

- A **function** runs on `GET`. The server blocks writes. An **action** runs on
  `POST` and can change data, like saving the book the club picked.
- The host checks access as the verb runs. See [one verb, two callers](docs/guides/caller-walkthrough.md)
  for a library where a staff member and a visitor get different answers at the same URL.
- Wasmtime runs uploaded code in a WebAssembly sandbox. The host limits compute,
  memory and elapsed time, and verbs that call each other share a budget. Owners
  and operators can [measure fuel per call](docs/http-api.md#compute-per-call). Code has
  no direct network access. An operator can allow [specific outbound calls](docs/guides/egress.md).

Before accepting uploads from others, review the [security model](docs/architecture/security-model.md),
[known limits](docs/project/limits.md) and [production checklist](docs/operate/production.md).

## Build with restactd

| I want to… | Start here |
|---|---|
| Adapt a request handler | [Coming from Express, FastAPI or Workers](docs/start/coming-from-frameworks.md) |
| Write a verb | [JavaScript](docs/guides/javascript.md), [Python](docs/guides/python.md), [Rust SDK](sdk/README.md) or [another WebAssembly toolchain](docs/authoring-verbs.md#language-agnostic-uploads) |
| Explore a running server | [`restact` CLI](docs/cli.md), [HTTP API](docs/http-api.md) and [browser playground](examples/playground/README.md) |
| Give an agent tools | [Call a verb over MCP](docs/guides/agent-walkthrough.md), [`restact mcp` bridge](cli/docs/mcp/README.md) and [plugins for Claude Code, Codex and Cursor](plugins/README.md) |
| Build an application | [Multi-user tutorial](docs/start/tutorial.md), [call restactd from a browser app](docs/guides/browser-apps.md) or [embed restactd in a Rust application](docs/building-applications.md) |
| Run a service | [Docker](docs/operate/docker.md), [storage and PostgreSQL](docs/operate/storage.md), [configuration](docs/configuration.md) and [monitoring](docs/operate/observability.md) |
| Implement REST:ACT | [Protocol drafts](https://github.com/restact/restact) and the [HTTP conformance suite](conformance/README.md), which tests the features a server advertises |
| Work on the server | [Architecture](docs/architecture.md), [subsystem notes](docs/README.md#architecture), [design decisions](spec/decisions/README.md) and [development setup](docs/development.md) |

## Support and contributions

See the [documentation](docs/README.md), [release notes](CHANGELOG.md) and
[GitHub releases](https://github.com/restact/restactd/releases). [Install](docs/start/install.md)
covers Linux on x86-64 and arm64, Apple silicon macOS and container images.

[Report a bug or request a feature](https://github.com/restact/restactd/issues).
For vulnerabilities, [report privately](SECURITY.md) through GitHub or email
<security@restact.org>.

## License

[Apache License 2.0](LICENSE). Contributions use the same license and require a
`Signed-off-by:` line on every commit. See [Contributing](CONTRIBUTING.md).
Release archives and images include [third-party license notices](release/notices/).
