# restact

The command line and client library for [REST:ACT](https://github.com/stackumi/restactd) hosts.

- `restact` talks to any compliant host over HTTP: discovery, deploying and invoking verbs, reading
  and writing object data.
- `restact mcp` bridges a host's verbs to the Model Context Protocol, so an agent can call them as tools.
- As a library (`default-features = false`) it is the protocol-generic client core: `HostClient`,
  discovery parsing, RFC 9457 problem documents and a route builder that keeps untrusted path
  segments from escaping their place.

Install with `cargo install restact --locked --version 0.1.0-rc.1` (Cargo installs a
prerelease only when the version names it). Usage and the full command list are in
[docs/cli.md](https://github.com/stackumi/restactd/blob/main/docs/cli.md).
