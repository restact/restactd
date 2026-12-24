# Call a host from a browser app

This page is for the author of a web app, served from its own origin, that calls a restactd host: how the browser is allowed to reach the host, how the app sends its token, and how to show a verb's HTML. The server side of sign-in is in [Add authentication](authentication.md#sign-in-from-a-browser-app).

## Let the browser call the host

A page on another origin can call the host only if its origin is in `RESTACT_CORS_ALLOW_ORIGIN`, and a host reached under a name other than `localhost` needs that name in `RESTACT_ALLOWED_HOSTS` ([Configuration](../configuration.md#core)). Send the token as `Authorization: Bearer <token>`; a page on another origin can send only the request headers the host's CORS allows, and the host's responses never allow credentials, so a cookie does not carry the login. Keep the token in a variable rather than `localStorage`, as [Sign in from a browser app](authentication.md#sign-in-from-a-browser-app) explains.

Your script can send `Authorization`, `Content-Type`, `If-Match`, `If-None-Match`, `Idempotency-Key`, `Prefer`, `Restact-Write-Scope`, `Last-Event-ID`, `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`, and read `ETag`, `Location`, `Retry-After`, `Link`, `Allow` and `WWW-Authenticate` from any response, a refusal included, so it can make a write conditional and wait as long as a `429` or `503` asks. A field that belongs to a feature is allowed or exposed only while the host advertises the feature; [Configuration](../configuration.md#core) has the full lists. An HTTP verb's declared request headers are not allowed from another origin.

A page in a sandboxed frame sends `Origin: null`; how the host treats it, and what it may read with a sub-token, is in [Hand out a path-scoped sub-token](authentication.md#hand-out-a-path-scoped-sub-token).

## Show a verb's HTML in your app

A verb deployed with `produces=text/html` answers with HTML that you may want inside your own page. Deploy one to try the snippet below:

```sh
cat > page.js <<'EOF'
function invoke() {
  return "<h1>Hello from a verb</h1><p>Rendered by demo:page.</p>";
}
EOF
restact deploy page.js --verb demo:page --kind function --produces text/html --exec public
```

An `<iframe src>` pointing at the verb works only when the page is on the host's own origin. Every verb response carries `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox`, and `frame-ancestors 'self'` refuses a frame on any other origin. The trailing `sandbox` also gives the response an opaque origin and stops its scripts. The reasoning is in the warning under [Deploy a verb](../http-api.md#deploy-a-verb). A frame loaded from its URL cannot send an `Authorization` header either, so on a host that requires authentication it would run the verb as an anonymous caller (or as the proxy's identity behind one).

An app on another origin fetches the HTML and hands it to a frame itself. The host's policy does not travel with a `srcdoc` or `blob:` frame, so the frame's own `sandbox` attribute is the only barrier between the verb's output and your page:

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

A bare `sandbox` attribute applies every restriction: no scripts, no forms, no popups, no navigation of your page, and an opaque origin, so the frame cannot read your page's DOM, cookies or storage and your page cannot read the frame's. That suits verb output that is plain HTML and CSS. Add a keyword only for something the page needs, such as `allow-scripts` for HTML whose script you have reviewed, and never add `allow-same-origin`: the verb's HTML comes from whoever uploaded the verb, and a frame that shares your origin can read and change your page. A frame with `allow-scripts` and no `allow-same-origin` still cannot touch your page, but it can make requests of its own.

To load it from a `blob:` URL instead, which keeps a large document out of an attribute, build the URL from the same text and release it once the frame has loaded:

```js
const frame = document.getElementById("verb-view");
const url = URL.createObjectURL(new Blob([await res.text()], { type: "text/html" }));
frame.addEventListener("load", () => URL.revokeObjectURL(url), { once: true });
frame.src = url;
```

Under authentication the call runs as the token's subject like any other, so the frame shows what that caller may see.

## See also

- [Add authentication](authentication.md): the host side of sign-in, tokens and proxies.
- [HTTP API](../http-api.md): CORS behaviour and the response headers every verb carries.
