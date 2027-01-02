# Call a host from a browser app

If your app and restactd use different origins, configure the host to accept
requests from the app. For example, a page on a different port counts as a
different origin, even on the same machine. For server-side sign-in, see
[Add authentication](authentication.md#sign-in-from-a-browser-app).

## Let the browser call the host

On the server, add the app’s origin (scheme, hostname and port) to
`RESTACT_CORS_ALLOW_ORIGIN`. If the browser reaches the API through a custom
hostname instead of a loopback name like `localhost`, add that hostname to
`RESTACT_ALLOWED_HOSTS` ([Configuration](../configuration.md#core)).

In the app, send the token as `Authorization: Bearer <token>`. The host’s CORS
responses never allow credentials, so you can’t rely on a login cookie. Keep
the token in a variable and avoid `localStorage`, as
[Sign in from a browser app](authentication.md#sign-in-from-a-browser-app) explains.

CORS limits which headers your script can use across origins.

- Your script can send `Authorization`, `Content-Type`, `If-Match`, `If-None-Match`,
  `Idempotency-Key`, `Prefer`, `Restact-Write-Scope`, `Last-Event-ID`,
  `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`.
- It can read `ETag`, `Location`, `Retry-After`, `Link`, `Allow` and
  `WWW-Authenticate` even on error responses. You can use the entity tag to
  make a conditional write or wait the requested time before retrying a
  `429` or `503`.
- When the host advertises `invocation-compute-units`, a script can send
  `Prefer: restact-compute-units` and read [`Restact-Compute-Units`](../http-api.md#compute-per-call)
  if the host returns it.

Headers tied to a feature are available only while the host advertises it.
See [Configuration](../configuration.md#core) for the full lists. An HTTP
verb’s own header declarations don’t grant cross-origin access to those headers.

A page in a sandboxed frame with an opaque origin sends `Origin: null`.
See [Hand out a path-scoped sub-token](authentication.md#hand-out-a-path-scoped-sub-token)
for how the host handles that origin and which data the frame can read.

## Show a verb's HTML in your app

To try this with a verb that returns HTML (`produces=text/html`), deploy this
function on a local host with JavaScript enabled.

```sh
cat > page.js <<'EOF'
function invoke() {
  return "<h1>Hello from a verb</h1><p>Rendered by demo:page.</p>";
}
EOF
restact deploy page.js --verb demo:page --kind function --produces text/html --exec public
```

You can point an `<iframe src>` directly at the verb only if your app shares
the host’s origin. Every verb response carries `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox`.
The `frame-ancestors 'self'` directive blocks embedding on other origins.
The trailing `sandbox` gives the response an opaque origin and stops its scripts.
See the warning under [Deploy a verb](../http-api.md#deploy-a-verb).

Even on the same origin, you can’t attach your `Authorization` header to a
frame loaded directly from a URL. The host sees an anonymous caller unless
a proxy supplies an identity.

If your app runs on a different origin or needs to send a token, fetch the
HTML and pass it to the frame. The host’s policy doesn’t carry over to a
`srcdoc` or `blob:` frame. **Keep the frame’s `sandbox` attribute** to isolate
the verb’s HTML from your page.

```html
<iframe id="verb-view" sandbox title="Verb output" width="100%" height="320"></iframe>

<script type="module">
  const token = ""; // your bearer token; leave empty on a host with no authentication
  const res = await fetch("http://127.0.0.1:8080/act/demo:page", {
    headers: token ? { Authorization: "Bearer " + token } : {},
  });
  if (!res.ok) throw new Error("the verb answered " + res.status);
  document.getElementById("verb-view").srcdoc = await res.text();
</script>
```

For plain HTML and CSS, leave `sandbox` empty. This blocks scripts, form
submissions, popups and navigation of the parent page. The frame has an
opaque origin, so neither page can read the other’s DOM, cookies or storage.

Relax a restriction only if the page needs it. For example, use `allow-scripts`
only for scripts you’ve reviewed. **Never add `allow-same-origin`**. Whoever
uploaded the verb controls the HTML, and a frame that shares your origin can
read and change your page. A frame with `allow-scripts` and no
`allow-same-origin` still can’t touch your page, but it can make its own requests.

For a large document, use a `blob:` URL to keep the HTML out of the attribute.
Replace the final line of the script above with this code. It releases the
URL once the frame loads.

```js
const frame = document.getElementById("verb-view");
const url = URL.createObjectURL(new Blob([await res.text()], { type: "text/html" }));
frame.addEventListener("load", () => URL.revokeObjectURL(url), { once: true });
frame.src = url;
```

With either approach, the token determines which caller the host sees.

## See also

- [Add authentication](authentication.md): the host side of sign-in, tokens and proxies.
- [HTTP API](../http-api.md): CORS behaviour and the response headers every verb carries.
