# Status and roadmap

restactd is pre-1.0 software. The WIT contract that compiled verbs depend on freezes at outside adoption, the first public release or earlier if the maintainer declares it; until then it changes rarely and only with the maintainer's approval. The HTTP surface and the optional features are still moving.

## What freezes at release

- The WIT package `rest-act:plugin@0.1.0`. After the freeze (the first public release, or earlier if the maintainer declares it) its declarations do not change, and new capabilities are added beside it, so a verb compiled then keeps linking. Before that, a change needs the maintainer's approval. See [WIT interfaces](../reference/wit.md#stability).

See also [Stability and versioning](stability.md), [Limits, and when not to use restactd](limits.md) and the [Glossary](../reference/glossary.md).

## What is checked

The HTTP core follows the draft specification and is checked by the conformance suite: the `/v1/<object>:<verb>` addressing grammar, the function and action methods (`GET` and `POST`), the data plane for objects, problem-document errors, and the discovery document at `/.well-known/restact`. No tagged release promises it yet.

## What can still change

- The details of the HTTP surface outside the core, including management routes and the shape of descriptors.
- The optional features. Each is advertised by a token in discovery, and a client must not assume one it has not seen advertised. The [feature table](../reference/features.md) says which are on by default and which an operator turns on.
- Configuration names and defaults in [Configuration](../configuration.md).

## The specification

REST:ACT is specified in `draft-byrd-restact-protocol-00`, written as an Internet-Draft and not yet submitted to the IETF, in the [Specification repository](https://github.com/stackumi/restact-specs) together with the registries (feature tokens, verb property names, capability interfaces, source languages). The draft is not an adopted standard and can change. restactd is the reference implementation, and the conformance suite is the executable form of the draft's requirements.

## Releases and versioning

There is no tagged release yet. The release workflows run on tags that start with `v`: one publishes prebuilt `restact` client binaries (which include the `restact mcp` bridge) to a GitHub Release, and one builds and pushes the container image. Until a tag exists, build from source; see [Install](../start/install.md).

## Roadmap

Planned work is tracked as GitHub issues in the [restactd repository](https://github.com/stackumi/restactd/issues). Issues carry a type label and an area label. Search there for open work, or open an issue to propose something. See [Contributing](contributing.md).
