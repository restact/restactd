# restact

Use the command line to work with a [REST:ACT](https://github.com/restact/restact)
server from your shell, or add the Rust client library to your application.

- Use `restact` to discover a server’s features, deploy and call verbs, and read and write objects.
- Use [`restact mcp`](https://github.com/restact/restactd/blob/main/cli/docs/mcp/README.md) to offer verbs as tools through the Model Context Protocol.
- For the Rust HTTP client alone, set `default-features = false`. The library
  provides `HostClient`, discovery parsing, RFC 9457 problem documents and a
  route builder that encodes untrusted path segments.

## Install

Use a [client archive](https://github.com/restact/restactd/blob/main/docs/start/install.md#download-a-release)
if one is available for your platform, or install from the root of a
[repository checkout](https://github.com/restact/restactd) with the pinned Rust toolchain.

```sh
cargo install --locked --path cli
```

For a version published on crates.io, set `VERSION` to the exact crate version
without a leading `v`. Include the full `-rc.N` suffix for a release candidate.
Cargo skips prereleases unless you name one explicitly.

```sh
VERSION=0.1.0-rc.2
cargo install --locked --version "$VERSION" restact
```

Run `restact --help` to see the available commands. The
[command reference](https://github.com/restact/restactd/blob/main/docs/cli.md)
explains how to choose a server, supply a token and interpret exit codes.
