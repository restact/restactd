# Playground

Use the playground to deploy a verb and call it from your browser. Try a
greeting, inspect the caller’s identity or compare two counters. One keeps a
separate count for each object. The other shares a count across all objects
that match the route. All four examples are available in JavaScript and Python.

The page also shows discovery results, runs a conformance self-check and lets
you edit policies, data properties and objects over HTTP. The static page needs
no build step and loads no scripts from the REST:ACT host.

The playground sends no credentials. Use the open local host that `make run`
starts. Anyone who can reach it can change code and data.

## Run it

Build the host and the runner for your chosen language first. From the
repository root, run the first command in one terminal and the second in
another. Leave both running.

```sh
make run          # the host on 127.0.0.1:8080, with the example content and the page's origin admitted
make playground   # the page on 127.0.0.1:9160 (PLAYGROUND_PORT overrides it)
```

Open `http://127.0.0.1:9160`. To start both servers and open the page with
one script, use `scripts/demo.sh` instead of the two commands above.

Choose a language, select **Hello (function)**, then click **Deploy** and
**Invoke**. The sample input Ada should give you the greeting "Hello, Ada!"
Change the input and click **Invoke** again without redeploying.

## Pointing it at another host

The page sends every request to the displayed base URL, initially
`http://127.0.0.1:8080`. To switch hosts, edit the base field and press
Enter or click **Refresh**. You can also open the page with `?host=` as in
this example.

```
http://127.0.0.1:9160/?host=http://127.0.0.1:9181
```

Only `http:` and `https:` are accepted. Any other scheme selects the
default host. Since the page and host use different origins, the host must
allow requests from the page’s origin.

## CORS

`make run` and `make docker-run` allow both loopback names on port 9160
with this setting.

```
RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160
```

Only those two origins are allowed. If you change `PLAYGROUND_PORT`, set
`RESTACT_CORS_ALLOW_ORIGIN` to match the new port yourself. The preset for
`make run` stays at 9160. If you start the host another way, set the variable
to the origin you open in your browser (see `docs/configuration.md`).

`scripts/verb-contract-test.sh` pins this preset: a preflight, a deploy and an invoke from the page's origin
succeed, and an unlisted origin is refused.

## Files

- `index.html`, `play.js`, `style.css`: the page. Every value read from the host is passed through `esc()`
  before it reaches the DOM. A meta Content-Security-Policy allows no inline script or style and no third-party
  request, only calls to the host (`connect-src http: https:`), and every call sets `redirect: "error"`.
- `examples/`: the six example scripts the page deploys. The seed bundle (`examples/restact-seed.json`) deploys the
  same files at host start.
- `play.test.mjs`: node tests for the output encoding and the page's behaviour (`make js-test`).

Keep unrelated files out of this directory. `make playground` serves everything
in it.
