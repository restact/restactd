# Introduction

[REST:ACT](https://github.com/restact/restact/blob/main/concepts.md) is an open
HTTP protocol that lets people add features to a running web application.
With permission, you can attach a program to a resource and give other people
a URL to run it. The Rust server in this guide is called **restactd**.

Suppose your book club keeps a list of books on its website. Every month
someone asks, “Which books have 300 pages or fewer?” A member can write a
filter or ask an AI agent to draft one, review the code and publish it on
the club’s site. Now anyone with access can open a link to get a shortlist.

Members can change how the library works for the next visitor. That’s the
idea behind a **mutable web**. REST:ACT draws inspiration from LambdaMOO, an
online world where people could build a room and program the objects in it.

## What changes on the site?

The library is an **object**. It has a URL and stores a list of books. The
filter is a **verb**, a small program attached to that object. A member with
permission can upload the verb while the server is running.

| Request | What the club gets |
|---|---|
| `GET /act/library` | The library’s data, including its `books` array. |
| `GET /act/library:shortlist?input=300` | The titles of books with 300 pages or fewer. |
| `POST /act/library:pick` | A way to record the club’s choice. |

The club picks *Foundation* and decides to leave its last pick off the next
shortlist. A member [updates the filter](quickstart.md#change-the-rule-at-the-same-url)
once. Everyone’s bookmarks still work, and an
[agent can call the same function as a tool](../guides/agent-walkthrough.md#ask-an-agent-for-the-shortlist).
Each call checks the current books and the latest pick on the server. Only the
matching titles come back, so the agent can answer without fetching the whole
library. See [how the URLs work](../concepts/overview.md).

## Which server should I use?

**restactd** is the main reference implementation of REST:ACT. It’s a Rust
server for applications where people can upload code, including enterprise
systems where customers share a host. You can run it on its own or
[embed it in a Rust application](../building-applications.md).

For a quick project in JavaScript or TypeScript, or to add REST:ACT to an
existing Hono, Express or Fetch app, see
[restact-js](https://github.com/restact/restact-js). restactd itself accepts
[WebAssembly components](../guides/rust.md) and, with the corresponding
[runners installed](../concepts/language-tiers.md),
[JavaScript](../guides/javascript.md) and [Python](../guides/python.md) source.

## What if someone uploads hostile code?

restactd assumes an upload may be malicious. It runs uploaded code in a
WebAssembly sandbox, restricts the host operations it can use and limits
compute, time and memory. By default a verb runs with its caller’s permissions.
Sharing the shortlist with another member gives them no extra access to the
library. [Try one verb with two callers](../guides/caller-walkthrough.md) to see
how the same URL can give two people different answers.

The local example has no authentication. Everyone who can reach it shares one
identity, so keep it on loopback. For a shared deployment, you choose how to
[authenticate users](../guides/authentication.md), which data they can access,
how much work each tenant can do and whether to
[isolate calls in separate processes](../operate/storage.md#pick-an-executor).

restactd is **pre-1.0**. Its HTTP API can change. The WebAssembly interface
`rest-act:plugin@0.1.0` is frozen and only grows, so verbs you compile today
keep linking. restactd hasn’t had an independent security audit. Review the [security model](../architecture/security-model.md),
[known limits](../project/limits.md) and [production checklist](../operate/production.md)
before you accept other people’s code.

## Where to start

- [Install restactd](install.md) and [build the club’s shortlist](quickstart.md).
- [Build a shared bookmark collection](tutorial.md) with two users, search and a hook that reacts to new links.
- [Connect an agent](../guides/agent-walkthrough.md) to find and call a verb as an MCP tool.
- [Explore the repository](../development.md#repository-layout) or [check another server](../reference/conformance.md) against the [protocol drafts](https://github.com/restact/restact).
