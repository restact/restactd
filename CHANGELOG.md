# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- `restactd healthcheck [--ready] [--timeout D]` probes `/healthz` or `/readyz` on the `RESTACT_BIND` address. The container `HEALTHCHECK` uses it and the runtime image no longer installs `curl`.
- `restactd token mint --sub S [--role R] [--group G] [--scope S] [--claim K=V] [--ttl D] [--json]` signs an HS256 bearer token with the `RESTACT_JWT_SECRET` in the environment.
