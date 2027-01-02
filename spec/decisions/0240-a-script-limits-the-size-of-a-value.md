---
status: accepted
amends: [25, 71]
summary: >-
  A script gives getManyAt, query and querySelect a limit, maxBytes, for the size of one value. The runner does not
  parse a larger value: it leaves it out and lists its name in tooLarge. It sees only what the caller may read. Without
  the option nothing changes. In JavaScript an options object with an unknown member is refused. No token of its own:
  object-get-many covers it.
---
# ADR-0240: A script limits the size of a value that it reads (restactd#2908)

**Status.** Accepted. · **Amends:** ADR-0025 (`None` for an optional argument, the request of `llm.complete`),
ADR-0071 (`query` and `query-select` in a script) · **Feature token:** none of its own, `object-get-many` covers it ·
**Driven by:** https://github.com/restact/restactd/issues/2908 · **Relates to:** ADR-0024, ADR-0083, ADR-0116,
ADR-0126, ADR-0230, ADR-0231, ADR-0237, ADR-0238.

No WIT function and no schema changes. The source-language registry has the declarations.

## Context

The server hands a property value to a verb as text: a string, or JSON. A compiled verb can look at the length before
it parses. A script gets values that its runner has parsed already, and parsing costs many times what copying the text
does. At the default budget of 200 million units of fuel, one list of numbers of about 360 KB in JavaScript, or about
120 KB in Python, ends the invocation with `cpu-budget`. The script cannot catch that, because the runner it runs in
is ended. In a page of `query` the whole page is lost and with it the cursor, so a script cannot list past such a row.

Whoever may write one property can do this to every script that reads it. Everything else that a script receives, such
as its input, the answer of a composed verb or of a model, a claim or a header field, arrives as a string, and the
script can check the length before it parses.

## Decisions

- **D1. `maxBytes`** (`max_bytes` in Python) is an option of `getManyAt`, `query` and `querySelect`. The runner does
  not parse a value that is larger. It leaves the value out and lists its name in `tooLarge` (`too_large`).
- **D2. What is counted.** The bytes of the value as the server hands it over: the UTF-8 form of a string, the JSON
  text of anything else. A `maxBytes` in a property declaration counts the same (ADR-0238), so a value that fits one
  fits the other at the same number. Strings are limited too, because making a long one costs a script compute as
  well.
- **D3. What comes back.** `getManyAt` with the option returns `{ properties, tooLarge }`, and without it the
  properties alone, as in ADR-0237. With the option each row of `query` and `querySelect` has `tooLarge`. An order
  value that is the value of a property follows the same rule: over the limit it is `undefined` (`None`), and the name
  is in `tooLarge` also when the property was not asked for. `tooLarge` has each name once, in byte order, and is
  empty when nothing was left out.
- **D4. Access comes first.** The runner sees only what the server gave it, after every read rule. A value that the
  caller may not read is in neither list. `tooLarge` names only what the same call without the option would return.
  The rows, their order, the page, the cursor and the read set (ADR-0083) are the same with and without the option.
- **D5. The limit is an integer of at least 1.** Anything else throws `invalid-input` before anything is read, `null`,
  `undefined` and `None` included. For other options these mean that there is none. Here they would leave a script
  without the limit it asked for, and nothing would show it.
- **D6. Unknown members.** In JavaScript an options or request object with a member that the function does not have
  throws `invalid-input` before the call: `query`, `querySelect`, `getManyAt`, `composeLimited` and `llm.complete`. In
  Python an unknown keyword is refused already, and a request of `llm.complete` with an unknown key is refused as
  well. An option that is misspelled, or that the server does not have, is therefore an error and not a call without
  it. Only the object's own members are checked, not those of an object inside it.
- **D7. `get` and `getAt` have no options.** `getManyAt(path, [name], { maxBytes })` is the limited read of one
  property. In JavaScript an object that is not an array, given to `get` or `getAt` after the last argument, throws
  `invalid-input`.
- **D8. Tiers.** Scripts only. A compiled verb gets the text and compares its length. Work in a native verb uses no
  fuel.
- **D9. No token and no switch of its own.** A server that advertises `object-get-many` and runs a script language has
  the option in all three functions of that language.
- **D10. Backends and stores.** The check is in the runner component, which both executor backends use. The server,
  the stores and the messages between worker and server do not change.

## Alternatives considered

- **A limit in the WIT functions.** The server would leave the value out. It saves the copy, which costs almost no
  fuel, and it changes three functions, every binding and the Objects draft.
- **Functions of their own in the script,** as in ADR-0230. An older runner would not have them, which is loud. With
  D6 an option is loud too, and there is one function for each read and not two.
- **A function that gives the text,** for the script to check and parse. It protects nobody who lists, since a page
  holds many values, and three strings of 1 MB outside ASCII already use up the default budget.
- **The size of each property in `shape-at`.** A second call, and the value can change between the two.
- **A refusal when a value would cost more than what is left.** A guest cannot see what is left, and the cost of one
  byte differs by a factor of more than 80 between values.
- **A `cpu-budget` that the script can catch.** The budget is what ends a verb that does not want to end.
- **A helper verb behind `composeLimited`** (ADR-0231). It needs no change, but it takes one of the few calls an
  invocation has for each value, the limit in fuel is a guess, and a page that fails in the helper gives no cursor, so
  the script still cannot list past the row.
- **A limit that is always on.** One that admits a useful document is too high to protect a page, and a lower one
  breaks scripts that read documents.
- **A limit that the deployer sets.** One number for every read of the verb, and a change to the deployment schema.
  The code that has to handle a value that was left out is in the script.
- **A property that throws when the script reads it.** Nobody could overlook it, but a Python `dict` cannot do it, and
  in JavaScript turning a whole row into JSON would throw as well.
- **Parsing on first use.** It moves the end of the invocation to a place the author does not expect, and the script
  still cannot ask for the size.

## Consequences

- A script can list and read what others write, and go on past a value that is too large. Leaving one out costs almost
  nothing.
- The limit is for one value. What a call can cost is bounded by rows times names times `maxBytes`, and the guide says
  how to choose it.
- A call without the option costs what it did, except for reading the names of the members of an options object.
- A script that does not set the option is not protected. For a property that the application declares, a `maxBytes`
  in the declaration refuses the write, and protects every reader.
- The form of `getManyAt`'s answer depends on the option.
- A script that does not look at `tooLarge` takes a value that was left out for one that is not set.
- The cursor of a page that is ordered by a property carries the last row's value, whatever its size. A script orders
  by path, or by a property whose size is limited by its declaration.
- Inherited and `shared` values of up to 32 MiB (ADR-0237 D6) are still copied into the script's memory before the
  runner measures them.

## Channel reach

Verbs only. The HTTP API, `restact mcp` and the server's `/mcp` do not change. The language guides, the typings and
the plugin sheet for the script contract have the option.

## Residual risk

Who may write a value can keep a script from getting that value by making it large, and could do so before by removing
or changing it. `tooLarge` tells the caller nothing that the caller could not read.

## References

The source-language registry, JavaScript and Python, "Values"; the Objects draft, "Object Data Access".
