# Playground

A static page for trying a REST:ACT host from a browser: it lists what the host advertises (the discovery
view and a conformance self-check), deploys a JavaScript or Python verb from four starter examples (hello, who am I, a per-object counter and a shared
counter, each in both languages), invokes it,
and edits its policy, data properties and objects over plain HTTP. There is no build step and no script is
loaded from the host.

The page does not hold a credential, so it works against an open host (no authentication configured), which
`make run` starts.

## Run it

Start a host and serve the page, in two terminals:

```sh
make run          # the host on 127.0.0.1:8080, with the example content and the page's origin admitted
make playground   # the page on 127.0.0.1:9160 (PLAYGROUND_PORT overrides it)
```

Then browse `http://127.0.0.1:9160`. `scripts/demo.sh` starts both and opens the page.

## Pointing it at another host

The page calls `http://127.0.0.1:8080` unless `?host=` names another base, and it shows the base it uses. Every call uses
that shown base; editing the base field takes effect on Refresh or Enter.

```
http://127.0.0.1:9160/?host=http://127.0.0.1:9181
```

Only `http:` and `https:` are accepted; any other value falls back to the default. The page is on a
different origin from the host, so the host must admit it (below).

## CORS

`make run` and `make docker-run` set

```
RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160
```

which admits the page at either loopback spelling of port 9160 and nothing else. If you override `PLAYGROUND_PORT`, set
`RESTACT_CORS_ALLOW_ORIGIN` to the matching origins yourself (`make run` still presets 9160). Browse the origin you listed. For a host started
another way, set the variable to the origin the page is served from (see `docs/configuration.md`). The host
does not expose `Allow` to cross-origin pages, so the page never reads it.

`scripts/playground-cors-test.sh` pins this preset: a preflight, a deploy and an invoke from the page's origin
succeed, and an unlisted origin is refused.

## Files

- `index.html`, `play.js`, `style.css`: the page. Every value read from the host is passed through `esc()`
  before it reaches the DOM. A meta Content-Security-Policy allows no inline script or style and no third-party
  request, only calls to the host (`connect-src http: https:`), and every call sets `redirect: "error"`.
- `examples/`: the six example scripts the page deploys. The seed bundle (`examples/restact-seed.json`) deploys the
  same files at host start.
- `play.test.mjs`: node tests for the output encoding and the page's behaviour (`make js-test`).

Only the bundle lives in this directory, since `make playground` serves it whole.
