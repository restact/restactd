# The model in one page

A REST:ACT URL can name both a resource and a program to run on it.
Consider the book club’s [quickstart](../start/quickstart.md) link.
In `GET /act/library:shortlist?input=300`, **library** names the object,
**shortlist** names a program attached to it and **300** is the input for
this call. REST:ACT calls the program a **verb**.

## One object, two verbs

The club creates the library with `PUT /act/library`. Its `books` property
holds an array of titles and page counts. A plain `GET /act/library` reads
the data back.

The club uses [`POST /act/modules`](../http-api.md#deploy-a-verb) to add two verbs.

| | `library:shortlist` | `library:pick` |
|---|---|---|
| Kind | Function | Action |
| Call | `GET /act/library:shortlist?input=300` | `POST /act/library:pick` |
| Input | The page limit in the URL | The title in the request body |
| Effect | Reads `books` and returns the titles that fit | Saves the title in `lastPick` |

The server enforces that distinction. A function can’t write data, publish an
event or call an action. Its response can be cached and revalidated. An action
can make changes if it has permission. Using the wrong method for either verb
returns `405`.

Both verbs return JSON. JavaScript and Python verbs declare `application/json`
by default. For a verb that returns plain text, set `produces=text/plain` when
you deploy it.

## Change the rule, keep the link

At first the filter returns `["Dune Messiah","Foundation"]`. Choosing
*Foundation* changes the library’s data. The filter still returns both books
because all it checks is the page count.

The verb’s code has its own URL. The author sends the revised filter to
`PUT /act/library:shortlist/code`. Now it reads `lastPick` as well as `books`,
so the very same `GET` returns `["Dune Messiah"]`. When the club picks
something else, *Foundation* becomes eligible again.

The verb also has a [policy, metadata and version history](../http-api.md#verb-properties).
To use the same rule across several libraries, bind one verb to a
[route pattern](verbs-and-objects.md) such as `clubs/{id}:shortlist`.
Each call works on the concrete object named in the URL.

## Whose permissions count?

On a server with authentication, a new verb is private to its deployer by
default. The owner can let other people run it by changing its `execute`
policy. The server still checks access to the data on each call.

By default, the verb acts as the **caller**. A member allowed to read the
library and run both verbs can get a shortlist. To save a pick, they also
need permission to write `lastPick`. A verb explicitly deployed with
`runs_as=owner` uses its owner’s identity without the owner’s roles or
scopes. The caller still needs permission to run it. See [Identity and authority](identity-and-authority.md).

## What can the program do?

A **capability** gives the verb a way to ask the server to do something.
For example, the object capability supplies `obj.get("books")` in JavaScript.
The server checks access when the verb asks. Uploaded code has no direct
access to the server’s files or network sockets.

If one verb [calls another](../guides/composition.md), the calls share a
compute budget and a deadline. Each verb has its own memory limit.
[Capabilities and budgets](capabilities-and-budgets.md) explains what happens
when a call runs out.

## How does a client find a verb?

`GET /.well-known/restact` lists the verbs visible to the caller. Check
`service.features` for optional features and `service.acceptedSourceLanguages`
before uploading code. [Discovery](discovery.md) also explains how to get
the live OpenAPI description. To follow a call through the server, see the
[request lifecycle](../architecture/request-lifecycle.md).
