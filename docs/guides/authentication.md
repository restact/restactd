# Add authentication

By default, restactd treats every caller as anonymous and allows anyone
who can reach the server to change code and data. Keep that setup local.
For a first test, use signed tokens to give Alice and Bob different access
to the same verb. If you already have an identity provider or an authenticating
proxy, you can use it to sign users in, including from a browser app.

## Prerequisites

- restactd built from source with the JavaScript tier ([Install](../start/install.md)).
- `curl` and `openssl`. Node is needed only for the OIDC section.

## Pick a mode

restactd resolves the caller in a fixed order and uses the first source that identifies someone:

1. A trusted identity header set by your proxy, if `RESTACT_TRUSTED_IDENTITY_HEADER` is configured.
2. An OIDC bearer token verified against your identity provider's keys, if `RESTACT_OIDC_*` is configured.
3. An HS256 bearer token signed with a shared secret, if `RESTACT_JWT_SECRET` is configured.
4. Anonymous.

A bearer token or identity header that fails verification is refused before any handler runs, on `/act` and on custom routes alike: `401`, or `403` for a delegated token on a custom route. It is never served as anonymous. A token whose `aud` names `restact-delegated` is refused `401` ("delegated tokens are not accepted by this server") on every credential carrier when delegation is not live, and an OIDC token naming that audience is refused `401` always, because delegated tokens are HS256-only on this host.

| Mode | Use it for |
|---|---|
| HS256 (`RESTACT_JWT_SECRET`) | Local development, tests and service-to-service tokens you mint yourself. |
| OIDC/JWKS (`RESTACT_OIDC_*`) | Production with an identity provider that publishes signing keys. |
| Trusted header (`RESTACT_TRUSTED_IDENTITY_HEADER`) | Production behind a proxy that already authenticated the user. |

## 1. Start restactd with HS256

```sh
SECRET=$(openssl rand -base64 48)
echo "$SECRET"
RESTACT_JWT_SECRET="$SECRET" cargo run -p restactd
```

Keep this test secret private. The server runs in the foreground, so you’ll
need the printed value in a second terminal to sign tokens. The host refuses
to start with a secret shorter than 32 bytes or the well-known example value
`replace-with-at-least-32-random-bytes`.

The log confirms the mode:

```text
auth: HS256 bearer tokens
…
object binding: strict
…
objects: a new object is readable by its owner only; $policy.read shares it, and inherit ["read"] on a folder shares what is below it
…
```

With authentication enabled, a new object is readable by its creator only.
Anonymous callers can still read what is shared with them. Deploys and data
writes (`PUT`, `PATCH` or `DELETE`) without a token return `401`.

`RESTACT_OBJECT_BINDING` now defaults to `strict`. Create the object before
deploying a verb on it or the host returns `409`. You must own the object
and be able to write it, or the host returns `403`. See
[Who may define a verb where](../configuration.md#who-may-define-a-verb-where).

```sh
curl -i -X PUT -H 'Content-Type: application/json' -d '{}' http://localhost:8080/act/x
```

```text
HTTP/1.1 401 Unauthorized
{"detail":"authentication required to mutate on this server",…}
```

## Mint a test token

An HS256 token is a signed JWT. `restactd token mint` signs one for a subject you name. It reads the secret from `RESTACT_JWT_SECRET` in its own environment, never from an argument, so run it where the secret is set (your shell, or `docker exec` into the container):

```sh
export RESTACT_JWT_SECRET='<the secret printed in step 1>'   # the secret the server runs with
ALICE=$(cargo run -q -p restactd -- token mint --sub alice --role editor --scope notes:read --scope notes:write --group eng --claim dept=platform)
BOB=$(cargo run -q -p restactd -- token mint --sub bob --role viewer)
```

Inside the container image, `restactd` is on the path: `docker exec <container> restactd token mint --sub alice`. The container needs `RESTACT_JWT_SECRET` in its environment, which it has when you passed it to the host.

`--role`, `--group`, `--scope` and `--claim K=V` repeat. The token lasts one hour unless you pass `--ttl` (`90s`, `5m`, `12h`, `7d`; the longest is `7d` unless the server sets a higher `RESTACT_JWT_MAX_TTL_SECS` (or `off`), and never more than `30d`; set the same value in the shell that mints, or the command refuses a `--ttl` over the cap). `--json` prints `{"token": ..., "expiresAt": ...}`, with `expiresAt` in Unix seconds. The command refuses a blank subject, one with leading or trailing whitespace, one with control or format characters (zero-width and bidirectional marks included), `anonymous`, a subject starting `client:`, and claim names the token already uses (`sub`, `exp`, `aud` and the like).

The claims restactd reads:

| Claim | Becomes |
|---|---|
| `sub` | the caller's subject (a verb reads it as an opaque per-owner identifier by default) |
| `roles` | an array of roles |
| `scope` | a space-separated list of scopes |
| `groups` | an array of groups |
| any other scalar | available by name through `caller.claim`, only for names the operator lists in `RESTACT_IDENTITY_CLAIMS` |

`exp` is required: a token without it is refused, as is one already expired or whose `exp` lies further ahead than `RESTACT_JWT_MAX_TTL_SECS` allows (seven days by default). `nbf`, when present, is honoured. `restactd token mint` also writes `iat`, the time it signed the token. restactd does not check `iat` on an HS256 token, so one without it is valid. A token whose subject is exactly `anonymous` is refused, because that name is reserved for unauthenticated callers.

## 2. Show who is calling

A verb can read the caller through the `caller` global. Save this as `whoami.js`:

```js
function invoke(input) {
  return JSON.stringify({
    subject: caller.subject(),
    anon: caller.isAnonymous(),
    roles: caller.roles(),
    scopes: caller.scopes(),
    groups: caller.groups(),
    kind: caller.subjectKind(),
  });
}
```

Create the object it lives on, then deploy the verb as Alice:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{}' \
  http://localhost:8080/act/me

curl -gX POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
  --data-binary @whoami.js \
  'http://localhost:8080/act/modules?verb=me:whoami&kind=function&lang=text/javascript'
```

```sh
curl -H "Authorization: Bearer $ALICE" 'http://localhost:8080/act/me:whoami'
```

```json
{"subject":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","anon":false,"roles":["editor"],"scopes":["notes:read","notes:write"],"groups":["eng"],"kind":"pairwise"}
```

## 3. See two users get different answers

A new verb is private to its owner. Bob, Carol and anonymous callers are refused:

```sh
curl -i -H "Authorization: Bearer $BOB" 'http://localhost:8080/act/me:whoami'
```

```json
{"detail":"may not execute 'me:whoami'","restact_code":"forbidden","status":403,…}
```

Anonymous callers get `401 authentication required` instead, since there is no identity to refuse.

Share the verb with anyone who has the `viewer` role. Policies are lists of matchers; the common ones are `public`, `owner`, `sub:<id>`, `role:<r>`, `group:<g>`, `scope:<s>` and `claim:<k>=<v>`:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"execute":["owner","role:viewer"]}' \
  'http://localhost:8080/act/me:whoami/policy'
```

Bob has the `viewer` role in his token, so his request now succeeds and reports his own identity. The `subject` values are illustrative: they differ on every server (see the next section).

```sh
curl -H "Authorization: Bearer $BOB" 'http://localhost:8080/act/me:whoami'
```

```json
{"subject":"ntlc-cHPrJ85kOESNUaA_v5L62pgP7Ai0000h2Vy3N4","anon":false,"roles":["viewer"],"scopes":[],"groups":[],"kind":"pairwise"}
```

Carol has a token with no roles (mint one with `CAROL=$(cargo run -q -p restactd -- token mint --sub carol)`), so she still gets `403`. To open a verb to everyone, deploy it with `exec=public` or use `{"execute":"public"}`.

A new object is private to whoever creates it. Alice creates a note:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"title":"private"}' \
  http://localhost:8080/act/notes/a1
```

When Bob reads `/act/notes/a1` he gets `404`, the same answer as for an object that does not exist. To share the note with him, Alice stores a policy that names him:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  -d '{"$policy":{"read":["owner","sub:bob"]}}' \
  http://localhost:8080/act/notes/a1
```

Bob can now read it and still not change it. One object can also [share everything below it](../concepts/identity-and-authority.md#share-what-is-below-a-folder).

## What a verb sees of the caller

By default `caller.subject()` is a **pairwise** identifier: an opaque 43-character value that is stable for one user towards one verb owner and differs between owners, so the `identity` interface does not tell a verb's author who the caller is, and does not let two owners link a caller across their verbs by it. `caller.subjectKind()` returns `"pairwise"`; `caller.claim()` returns nothing except names listed in `RESTACT_IDENTITY_CLAIMS`; roles, scopes and groups are unchanged. An operator can switch to real identities with `RESTACT_IDENTITY_DISCLOSE_REAL` (`subjectKind()` is then `"real"`, and discovery advertises `identity-real`). The operator side is in [Configuration](../configuration.md).

A verb that must record the real subject (to grant the caller later through a `prop:` matcher, say) calls `obj.setSubject(name)` or `obj.setSubjectAt(path, name)`, which store it in a property without returning it. An anonymous caller is refused: "the anonymous caller has no subject to write". Refusal messages say "may not …" and never name a principal.

Because that writes the caller's real name where the verb's owner can read it back, the caller has to consent first. While the host gives verbs pairwise subjects, `setSubject` and `setSubjectAt` in a frame that runs as the caller are refused with `403` `forbidden` unless the caller's credential carries the `identity:disclose` scope. Mint one with `restactd token mint --sub alice --scope identity:disclose`; with OIDC, the identity provider must issue `identity:disclose` in the token's scopes. The message names no principal, and the check comes before any look at the target object, so the refusal tells a caller nothing about it. Four cases differ:

- A delegated credential never consents, whatever scopes it holds, because its scopes are a snapshot of what the grantor held, not a choice to disclose to that client.
- A frame on a chain rooted in its verb's owner needs no scope, because the owner already has that subject: a `runs_as=owner` verb and the owner's own verbs it calls, a lifecycle hook, a schedule or subscription firing its registrant's own verb, and a caller invoking a verb they own. A schedule or subscription that fires someone else's verb is refused. So is a verb of yours that a third party's verb calls: the chain starts at the root, so someone else cannot use your ownership to pick where your subject is stored.
- Delegation does not change the owner case. A delegated caller who runs a `runs_as=owner` verb, or its grantor's own verb, stores the owner's subject. The scope never counts for a delegated credential.
- With `RESTACT_IDENTITY_DISCLOSE_REAL` set, `caller.subject()` already is the real subject and the call needs no scope.

Nothing is stored when the call is refused. There is no setting that turns the check off.

**Limits.** This is the `identity` interface only, not anonymity. A caller can still be revealed by:

- an action verb granted `object`, which can `setSubject` and then `get` the property (a caller who holds `identity:disclose`, or who calls a verb they own, unless creation is governed);
- hook input and event payloads, which carry real subjects;
- values clients stored in properties the verb can read;
- roles, scopes and groups, which are not withheld;
- a native verb whose embedder passes on what `real_subject()` returns; a native verb's own `subject()` is pairwise like an uploaded verb's.

A caller can check a verb's `interfaces` in discovery before using it. The `object` caveat is spelled out in [Object data](object-data.md).

## What just happened

The host checks the caller’s permission to execute the verb. By default the verb also reads and writes as that caller. With `runs_as=owner`, it switches to the owner’s subject after the execute check. The read-only `caller` interface describes the identity in use. See [Identity and authority](../concepts/identity-and-authority.md).

## Verify tokens from an identity provider

For production, have restactd verify RS256 or ES256 tokens against your provider's published keys. Set all three of the following. All three variables are required: setting only some of them (or any to an empty value) refuses boot and names what is missing. The JWKS URL must be `https://` (plain `http://` only to a loopback address). Confirm the boot line `auth: OIDC/JWKS verification enabled …`.

| Variable | Meaning |
|---|---|
| `RESTACT_OIDC_ISSUER` | The expected `iss` claim. |
| `RESTACT_OIDC_JWKS_URL` | The provider's JWKS URL. It must be `https://`, except for a loopback address in development. Redirects are not followed. |
| `RESTACT_OIDC_AUDIENCE` | The expected `aud` claim. Audience checking cannot be turned off. |

Optional settings: `RESTACT_OIDC_JWT_HEADER` (the header carrying the token, `Authorization` by default), `RESTACT_OIDC_SUBJECT_CLAIM` (default `sub`), `RESTACT_OIDC_ROLES_CLAIM` and `RESTACT_OIDC_GROUPS_CLAIM` (next section) and `RESTACT_OIDC_JWKS_TTL_SECS` (key cache lifetime, default 3600).

The signing algorithm is taken from the key (RSA means RS256, EC P-256 means ES256), never from the token header, so `alg: none` and algorithm-swap tokens are rejected. `exp`, `nbf`, `iat`, `iss` and `aud` are all checked. The host fetches the key set over HTTPS, so allow outbound access to your provider on port 443.

### Name the claims for roles and groups

The host reads roles from the top-level claim `roles` and groups from `groups`. If your provider puts them elsewhere, name the claim:

| Provider sends | Setting |
|---|---|
| `{"realm_access": {"roles": ["editor"]}}` (Keycloak) | `RESTACT_OIDC_ROLES_CLAIM=/realm_access/roles` |
| `{"https://example.com/roles": ["editor"]}` | `RESTACT_OIDC_ROLES_CLAIM=https://example.com/roles` |
| `{"teams": ["eng"]}` | `RESTACT_OIDC_GROUPS_CLAIM=teams` |

A value that starts with `/` is a JSON Pointer. Any other value is the whole name of one top-level claim, so `realm_access.roles` looks for a claim with a dot in its name. The named claim replaces the default.

The claim must be a list of strings. With a single string, or a list that holds anything else, the caller is signed in with no roles (or groups) and the host logs a warning that names the variable and the JSON type. If no token has carried a claim you named, the log says so as well. The startup line shows both names.

Name only a claim that your provider fills and users cannot edit: whoever can write the claim chooses their own roles. Every verb a user calls can read both lists, so do not name a claim that holds an address or an id. A delegation grant keeps the roles and groups it recorded, so revoke grants made while the setting was wrong.

### Try it without a provider

This Node script serves a key set on `127.0.0.1:9400` and prints a signed
token for each name you give it. Save it as `fake-idp.js`.

Stop the earlier HS256 server before trying this setup. Run the Node command
in one terminal and leave it serving keys. Run the remaining command in a
fresh terminal from the checkout root to start restactd with OIDC.

```js
const http = require('http');
const crypto = require('crypto');

const ISSUER = 'https://idp.example.test';
const AUDIENCE = 'restactd';
const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
const jwk = { ...publicKey.export({ format: 'jwk' }), kid: 'dev-key-1', alg: 'RS256', use: 'sig' };

const b64 = (b) => Buffer.from(b).toString('base64url');
function token(sub, extra = {}) {
  const now = Math.floor(Date.now() / 1000);
  const header = b64(JSON.stringify({ alg: 'RS256', typ: 'JWT', kid: jwk.kid }));
  const claims = b64(JSON.stringify({ sub, iss: ISSUER, aud: AUDIENCE, iat: now, nbf: now, exp: now + 3600, ...extra }));
  const sig = crypto.sign('RSA-SHA256', Buffer.from(`${header}.${claims}`), privateKey);
  return `${header}.${claims}.${b64(sig)}`;
}

for (const name of process.argv.slice(2)) console.log(`${name}=${token(name, { roles: ['editor'] })}`);

http.createServer((req, res) => {
  if (req.url === '/jwks') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ keys: [jwk] }));
  } else { res.writeHead(404); res.end(); }
}).listen(9400, '127.0.0.1');
```

```sh
node fake-idp.js alice bob        # prints alice=<token> and bob=<token>, then keeps serving

RESTACT_OIDC_ISSUER=https://idp.example.test \
RESTACT_OIDC_JWKS_URL=http://127.0.0.1:9400/jwks \
RESTACT_OIDC_AUDIENCE=restactd \
cargo run -p restactd
```

```text
auth: OIDC/JWKS verification enabled (issuer 'https://idp.example.test', aud 'restactd', header 'authorization', jwks 'http://127.0.0.1:9400/jwks')
```

Tokens pass through the same checks as HS256 ones. A token with a damaged signature answers `401` with `OIDC token verification failed`. When OIDC and HS256 are both configured, an OIDC token is tried first, and a token that is not an OIDC token falls through to HS256 so service tokens keep working. Keep the two sets of subject names apart, because both produce plain subjects and the same name is the same person.

## Hand out a path-scoped sub-token

A sub-token lets you give someone, or a browser page, read access to one part of the object tree without handing over your own credential. It is signed with the HS256 secret, so it exists only on a host that has `RESTACT_JWT_SECRET` set; an OIDC-only or trusted-header host has none. Discovery lists the feature as `path-scoped-tokens`, and `RESTACT_SUB_TOKENS=off` removes the route.

Any authenticated caller can mint one, with their own token or one from `restactd token mint`. An anonymous caller gets `401`. A sub-token cannot mint another, and neither can a principal acting through a delegated grant or the actor of a live grant it has exchanged, even with its own bearer token (`403`). The refusal of that actor [names the grants that bind it](../http-api.md#what-the-actors-refusal-names); ask their subjects to revoke them, or wait until they expire. On a host without `RESTACT_JWT_SECRET`, the route is mounted but an authenticated OIDC or trusted-header caller gets `501` `unsupported-feature`.

The prefix has to be an object that exists, so create it first if it does not:

```sh
curl -s -X PUT http://localhost:8080/act/notes/shared \
  -H "Authorization: Bearer $ALICE" \
  -H 'Content-Type: application/json' \
  -d '{"title": "shared notes"}'

curl -s -X POST http://localhost:8080/act/tokens/sub \
  -H "Authorization: Bearer $ALICE" \
  -H 'Content-Type: application/json' \
  -d '{"prefix": "notes/shared", "ttl_seconds": 600}'
```

```json
{"token": "eyJ…", "expires_at": 1793000000, "prefix": "notes/shared", "read_only": true}
```

| Field | Meaning |
|---|---|
| `prefix` | Required, a non-empty object path. The token covers that object and everything below it, matched on whole path segments: `notes/shared` covers `notes/shared/a` but not `notes/shared-old`. |
| `ttl_seconds` | Optional. Defaults to 300 and is clamped to between 1 and 900. |

You can mint a token only for a prefix that exists and that you can read yourself. A prefix that is absent and one you cannot read both answer `403`; a store fault while reading it answers `503`. A caller may make 30 mint requests a minute, counted in a fixed 60-second window per host process. A request counts once it passes body and prefix validation, so the read-check `403` and `503` and the no-secret `501` count, while a `401`, `400` or delegation `403` does not; past that the host answers `429` with `Retry-After: 60`.

The token does one thing: a `GET` or `HEAD` of the stored value of an object under the prefix. It cannot invoke a verb, read `?meta=` or a verb's management pages, subscribe to events, list collections, write, deploy, or reach any route an embedding application adds. Outside the prefix the answer is `403`.

```sh
SUB=eyJ…   # the "token" value from the mint response
curl -s -H "Authorization: Bearer $SUB" http://localhost:8080/act/notes/shared/todo   # 200 if that object exists
curl -s -H "Authorization: Bearer $SUB" http://localhost:8080/act/notes/private/diary # 403
```

A page running in a sandboxed frame sends `Origin: null`. When `RESTACT_CORS_ALLOW_ORIGIN` is set, the host accepts that origin for a valid sub-token on a plain `GET` or `HEAD`, so such a page can read the object; with CORS off, browsers block the read. The route is listed in the [HTTP API reference](../http-api.md#schedules-subscriptions-and-tokens). To show a verb's HTML in such a frame, see [Show a verb's HTML in your app](browser-apps.md#show-a-verbs-html-in-your-app).

## Run behind an authenticating proxy

If a proxy such as oauth2-proxy, Authelia or a cloud access gateway has already authenticated the user, restactd can take the identity from a header:

```sh
RESTACT_TRUSTED_IDENTITY_HEADER=X-Forwarded-User \
RESTACT_TRUSTED_ROLES_HEADER=X-Forwarded-Roles \
RESTACT_TRUSTED_GROUPS_HEADER=X-Forwarded-Groups \
cargo run -p restactd
```

`RESTACT_TRUSTED_SCOPES_HEADER` works the same way for scopes. The headers carry the subject and lists: roles and groups may be separated by commas or spaces, scopes by spaces only:

```sh
curl -H 'X-Forwarded-User: alice' -H 'X-Forwarded-Roles: viewer' \
     -H 'X-Forwarded-Groups: eng,oncall' 'http://localhost:8080/act/me:whoami'
```

```json
{"subject":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90","anon":false,"roles":["viewer"],"scopes":[],"groups":["eng","oncall"]}
```

> [!WARNING]
> restactd does not check a signature on these headers. Any client that can reach restactd directly can claim any identity by sending the header. Use this mode only when the proxy is the sole route to restactd, and the proxy removes any copy of these headers the client sends, including a roles, groups or scopes header it does not set itself. Keep restactd bound to a private address or network so nothing bypasses the proxy. Prefer OIDC when your provider supports it.

At startup the host logs which header it trusts, so the mode is never silent.

## Sign in from a browser app

Users sign in with your identity provider or with a proxy in front of
restactd. On each request, restactd checks a bearer token or reads an identity
header from a trusted proxy. It has no login page or login flow of its own,
sets no cookies and keeps no login sessions.

### A single-page app with an OIDC provider

The app signs the user in with the provider using the authorization code flow with PKCE, receives an access token, and sends it to restactd as `Authorization: Bearer <token>`. restactd never sees the login. It only checks the token against the provider's keys, as described in [Verify tokens from an identity provider](#verify-tokens-from-an-identity-provider), so the access token has to be a JWT signed with RS256 or ES256. A provider that issues opaque access tokens does not work here.

Configure restactd, reached at `https://api.example.com`, for an app served from `https://app.example.com` and a provider at `https://auth.example.com`:

```sh
RESTACT_OIDC_ISSUER=https://auth.example.com/ \
RESTACT_OIDC_JWKS_URL=https://auth.example.com/.well-known/jwks.json \
RESTACT_OIDC_AUDIENCE=restactd \
RESTACT_CORS_ALLOW_ORIGIN=https://app.example.com \
RESTACT_ALLOWED_HOSTS=api.example.com \
restactd
```

The issuer must match the `iss` in the provider's tokens exactly, trailing slash included. For the audience, register restactd with the provider as an API (some providers call it a resource server) and use the identifier you give it, so that access tokens issued for restactd carry it in `aud`. Do not use the app's client ID: the provider puts that in the app's ID token, and an ID token is not meant to be sent to an API.

`RESTACT_CORS_ALLOW_ORIGIN` takes the app's origin, which lets the browser call restactd from another origin. Keep the token in `Authorization`: a page on another origin can send only the request headers that restactd's CORS allows, and a custom `RESTACT_OIDC_JWT_HEADER` is not one of them. `RESTACT_ALLOWED_HOSTS` takes the host name the app uses to reach restactd. Without it, a request for that name gets `403`, and a non-loopback `RESTACT_BIND` refuses to start. Both variables are in [Configuration](../configuration.md#core).

Keep the access token in a JavaScript variable, not in `localStorage`. Any script on the app's origin can read `localStorage`, so a cross-site scripting bug can copy the token out and use it elsewhere until it expires. A token held only in memory is harder to copy, but the user signs in again after a reload unless the provider renews it, with a refresh token or its own session. Neither choice stops injected script from calling restactd as the user while the page is open, and restactd cannot tell that call from one the app made. Keep access tokens short-lived either way.

### Behind an authenticating proxy

With oauth2-proxy or a similar proxy, the proxy owns the login and the session cookie, and forwards each request to restactd with the user's identity in a header. Set `RESTACT_TRUSTED_IDENTITY_HEADER` as shown in [Run behind an authenticating proxy](#run-behind-an-authenticating-proxy). If the proxy forwards the browser's `Host`, list the public host name in `RESTACT_ALLOWED_HOSTS`, or restactd answers `403`. For a browser app:

- restactd must be reachable only through the proxy, and the proxy must remove the client's copy of every header restactd trusts: the identity header and any roles, groups or scopes header you configure, including one the proxy never sets. restactd checks no signature on them, and when a header appears twice it reads the first copy, so a proxy that adds its own value after the client's is not enough.
- Serve the app from the proxy's own origin. restactd's CORS responses never allow credentials, so a page on another origin cannot use the proxy's cookie to call restactd and read the answer.
- A page on another site can still make the browser send a request that carries the cookie, a form post for instance. restactd refuses a browser request from another origin when its method is not `GET`, `HEAD` or `OPTIONS`, and, while the MCP facet is mounted, any such request to `/mcp`, unless the origin is listed in `RESTACT_CORS_ALLOW_ORIGIN`. A listed origin passes that check on every request, form posts included, so with the app on the proxy's origin leave the variable unset.

A lone `*` in `RESTACT_CORS_ALLOW_ORIGIN` does less here. It still refuses a cross-origin request that a browser sends without a preflight check, such as a form post, but it lets through, from any origin, a request that needed a preflight and a `GET` to `/mcp`. For those it relies on the browser, which neither sends cookies with a preflighted request nor shows the page the answer to a request that carried them, unless the response allows credentials. restactd's responses never do, but a proxy that adds CORS headers of its own can. Leave the variable unset behind a cookie-session proxy.

### What restactd does and does not do

- It authenticates a request from a bearer token, HS256 or OIDC, or from the identity header of a proxy you trust, which it takes at face value. That is the whole of authentication.
- It sets no cookies and does not read them, so the app has to send the token itself. Its CORS responses never allow credentials.
- It stores no login state. Each request stands on its own token or header.
- It has no sign-up, invitations, user provisioning (SCIM) or login page. Your identity provider, proxy or app supplies them.

### Revoking access

**Stop one person.** Run `restactd subject refuse <name>` where the server's store can be reached. Every server applies it within seconds. It prints how many schedules, subscriptions, hooks and owner-run verbs it stops. If all are zero, check the spelling. Calls already running finish. `restactd subject allow <name>` undoes it.

Use it when somebody must be out now, whatever kind of credential they hold. `<name>` is the subject exactly as the token or the proxy's header carries it. A refused person gets the same `401` as an invalid token, and nothing they own is deleted. [Refuse a subject](../operate/storage.md#refuse-a-subject) has the details for containers and PostgreSQL.

A refusal does not stop:

- the same person without a credential, where a policy says `public`, or under another name
- verbs they wrote, when other people run them with their own authority
- connectors and secrets they own, for the people who may use them
- access they gave to other people

To hand their verbs and objects to somebody else, use [`POST /admin/reown`](../http-api.md#operator-ownership-recovery-post-adminreown) or [`restactd reown`](../operate/storage.md#move-ownership-offline).

**End only a credential.** What works depends on its kind:

| Credential | How access ends |
|---|---|
| OIDC token | Revoke the session at the provider and keep token lifetimes short. restactd checks `exp` and the signature, not the provider's session, so a token already issued works until it expires. |
| HS256 token | Rotate `RESTACT_JWT_SECRET`. That invalidates every token signed with the old secret, sub-tokens and delegated tokens included, for every user. There is no per-token revocation, but unless `RESTACT_JWT_MAX_TTL_SECS` is `off`, a token never outlives it (seven days by default). |
| Delegated token | The user who made the grant ends it with `DELETE /act/tokens/grants/{id}`, which answers `204`. restactd looks the grant up on every request, so tokens exchanged from it stop working at once. See the [HTTP API reference](../http-api.md#schedules-subscriptions-and-tokens). |
| Path-scoped sub-token | There is no revoke call. It lasts at most 15 minutes, and rotating `RESTACT_JWT_SECRET` also ends it. |
| Trusted header | The proxy's session ends the access; restactd keeps nothing. |

Ending a token does not end work that runs without it. Schedules, subscriptions, lifecycle hooks and `runs_as=owner` verbs keep running as their owner. The exception is one set up with a delegated token: it stops running when its grant ends. An event stream that is already open stays open for up to `RESTACT_SSE_MAX_SECS` (one hour by default).

## Keep a subject namespace for your own services

If you mint HS256 tokens for your own services under a naming scheme such as `agent:<workspace>:<name>`, reserve the prefix so an identity provider or proxy can never produce it:

```sh
RESTACT_RESERVED_SUBJECT_PREFIXES='agent:' restactd
```

A subject from OIDC or the trusted identity header that starts with a reserved prefix gets `401`; your HS256 tokens are unaffected. The same two sources also refuse subjects containing `:`, whitespace or an invisible format character. If your provider issues colon subjects on purpose (GitHub Actions, Kubernetes service accounts, SPIFFE), set `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`; the reserved prefixes still hold. Control characters in a subject are refused on every path.

## Check your setup

- A request without a token can read but not write. Verify with the `PUT` shown in step 1.
- `RESTACT_BIND` defaults to loopback. Set `0.0.0.0:8080` only when `RESTACT_JWT_SECRET`, OIDC or `RESTACT_TRUSTED_IDENTITY_HEADER` (for a proxy in front that authenticates) is set: with none of them the host refuses a non-loopback bind unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set. A non-loopback bind also needs `RESTACT_ALLOWED_HOSTS` (the host names clients use), or the host refuses to start.
- Store `RESTACT_JWT_SECRET` in your secret manager and rotate it like any signing key. Whoever holds it can mint a token for any subject.

## Next steps

- [Identity and authority](../concepts/identity-and-authority.md) explains runs-as-caller and ownership.
- [Production checklist](../operate/production.md) lists the settings to review before you expose a host.
- [Configuration](../configuration.md#authentication--authorization) has the full variable table.
