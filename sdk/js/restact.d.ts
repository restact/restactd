// Types for the globals the REST:ACT JavaScript runner installs into a verb script.
//
// This file is a script, not a module (it has no import or export), so the declarations below are
// global. The runner is QuickJS: there is no DOM and no Node, so build the project with
// "lib": ["ES2023"] and "types": [] to keep browser and Node-only names out of reach.
//
// The web-platform globals (TextEncoder, TextDecoder, URL, URLSearchParams, structuredClone, crypto, navigator,
// reportError, self, and the engine's atob, btoa, performance, queueMicrotask and DOMException) are declared in
// restact-web.d.ts, beside this file. queueMicrotask callbacks run inside the call.
//
// Property values are typed: a string, number, boolean, array or object (RestactValue). A string
// reads back as the same string, so the string "5" is not the number 5; narrow what obj.get returns
// before you use it. Verb input, compose and publish text, and a query predicate's value are strings.
//
// A call the host refuses throws an Error. The refusal's code (for example "forbidden" or
// "precondition-failed") is in the error message: split the message on "\u0001" and the code is
// the element at index 2. docs/authoring-verbs.md has a helper that does this.
//
// A function argument given as undefined is not the same as one left out: where a parameter is
// optional, leave it out.
//
// The script defines the entry point itself:
//   function invoke(input: string): string | number | boolean | object | Uint8Array | ArrayBuffer | null | undefined
// It is not declared here, so your own definition does not collide with it.
//
// A verb deployed with http=true may define function handle(input: string) instead. The host then
// calls handle, falling back to invoke when there is none or it is not a function, and handle
// returns an object with any of these members:
//   status:  an integer HTTP status; an absent status keeps what response.setStatus set, and a
//            returned one replaces it.
//   headers: an object of header names to string values. Names match without regard to case, a
//            returned header replaces an earlier response.setHeader call for that name, and
//            content-type is applied as response.setContentType.
//   body:    what invoke may return: a string, a Uint8Array, an ArrayBuffer, or a number, boolean or
//            object (sent as JSON); null or undefined is an empty body.
// Returning undefined is the same as returning {}. Any other key, or a value that is not an object
// (null and an array included), fails the call as invalid-verb-response. A response the host refuses,
// from a setter or from a returned member, fails the call the same way. Without http=true the runner
// never calls handle.
//
// For status and headers, undefined leaves the member absent, while null, a status that is not an
// integer and a header value that is not a string fail the call as invalid-verb-response. Only own
// properties of the returned object count. handle and invoke may be async: queued promise work (.then, await,
// queueMicrotask) runs to completion inside the call and a returned Promise answers its resolved value. An unhandled
// rejection, a job that throws and a Promise that never settles fail the call as script-error, whose message
// is shown only to a caller who may replace the verb's code. Jobs queued by the script's top level run before the entry is called, and jobs queued while the answer is read run before the call answers. A
// FinalizationRegistry cleanup callback runs as an ordinary job, at a time the engine chooses. request and response are declared as globals below, so a
// script that redeclares one at the top level shadows the runner's and TypeScript reports the clash.

/**
 * Write one line to the host log at info level. Takes any number of values of any type, joined with a space:
 * a string as itself, an Error as its name, message and stack, a function as [Function: name], a symbol as
 * Symbol(description), any other object as its JSON, anything else as String(value). A value that cannot be
 * formatted (an object with a cycle, a toJSON that throws) throws, and nothing is written. A line is cut at 64 KiB,
 * and the host drops a line over its own cap (4096 bytes by default) whole.
 */
declare function log(...data: unknown[]): void;

/**
 * The path of the API root as a client reaches it: the path prefix of the server's base URL, then "/act", for
 * example "/restact/act". The same in every call. Start a link with it, as in `apiRoot() + "/orders/17"`.
 * Needs the host-api-root feature.
 */
declare function apiRoot(): string;

/** Call another verb by path and name, such as "docs/a:summarize", and return its output text. */
declare function compose(verb: string): string;
declare function compose(verb: string, input: string): string;

/** The most one composeLimited call may use. Give at least one limit, above zero; null and undefined count as left out. */
interface RestactCallLimits {
  /** Compute of the called verb and everything it calls, in the host's compute unit. An integer. */
  fuel?: number | null;
  /** Time in milliseconds from the moment the called verb starts to run. An integer. */
  wallMs?: number | null;
}

/**
 * `compose` with limits for this one call, over the called verb and everything it calls. A call that passes one throws
 * call-limit, and the script goes on. A limit only tightens what the request has left. Needs the composition-limits feature.
 */
declare function composeLimited(verb: string, input: string | undefined, limits: RestactCallLimits): string;

/**
 * Publish an event on a topic, an object path. The verb needs the event grant, and the object's publish list (without
 * one, the server's default) must admit it. `data` is sent as text.
 */
declare function publish(topic: string, name: string): void;
declare function publish(topic: string, name: string, data: string): void;

/**
 * `publish` for an event that only the streams open now with `?ephemeral=1` receive, and that is never stored: no
 * id, no replay, no verb subscription. The checks and errors of `publish`; `data` may be at most 4096 bytes, with
 * the `$publisher` member counted. Needs the ephemeral-events feature.
 */
declare function publishEphemeral(topic: string, name: string): void;
declare function publishEphemeral(topic: string, name: string, data: string): void;

/** A property value: a string, or a JSON value. null is allowed inside an array or object, never as the value itself. */
type RestactValue = string | number | boolean | (RestactValue | null)[] | { [key: string]: RestactValue | null };

/** The names of the properties, children and verbs of one object. */
interface RestactShape {
  /** Names of the object's stored properties that the caller can read. */
  properties: string[];
  /** Full paths of the object's direct children that the caller can read. */
  children: string[];
  /** Names of the verbs bound to the object. */
  verbs: string[];
}

/** Options for obj.query. Every field is optional, and null counts as left out. */
interface RestactQueryOptions {
  /** Path prefix to search under. Empty or ending in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the call with `invalid-input`. The default is the whole store. */
  prefix?: string | null;
  /** Property to sort by. The default is path order. */
  orderBy?: string | null;
  /** Sort from high to low. The default is false. */
  descending?: boolean | null;
  /** Keep only objects whose property `key` equals `value`. */
  predicate?: { key: string; value: string } | null;
  /** Page size. The host caps it, and 0 or omitted means that cap. */
  limit?: number | null;
  /** The cursor from the previous page. Pass back exactly what you were given. */
  cursor?: RestactQueryCursor | null;
  /** The most bytes one value may have: UTF-8 for a string, JSON text for anything else. A larger value is left out and its name is in the row's `tooLarge`. A whole number of at least 1; null and undefined are refused. Needs the object-get-many feature. */
  maxBytes?: number;
}

/** What obj.getManyAt returns when it is given a limit. */
interface RestactManyProperties {
  /** The values within the limit, by name: an object without a prototype. */
  properties: { [name: string]: RestactValue | undefined };
  /** The names whose value is over the limit, in byte order. */
  tooLarge: string[];
}

/** Options for obj.querySelect. */
interface RestactQuerySelectOptions extends RestactQueryOptions {
  /** The properties to return, at most 1024. An empty array selects none. */
  properties: string[];
}

/** An opaque position in a query. Pass it back unchanged to get the next page. */
interface RestactQueryCursor {
  orderValue: string;
  path: string;
}

/** One object in a query page. */
interface RestactQueryRow {
  /** The object's path. */
  path: string;
  /** The properties the caller can read, by name. */
  properties: { [name: string]: RestactValue };
  /** The value of the orderBy property for this row, or undefined when it is over `maxBytes`. */
  orderValue: RestactValue | undefined;
  /** With `maxBytes`: the names whose value is over it, in byte order. Not set without it. */
  tooLarge?: string[];
}

/** One page of query results. */
interface RestactQueryPage {
  objects: RestactQueryRow[];
  /** The cursor for the next page, or null when there are no more rows. */
  cursor: RestactQueryCursor | null;
}

/** A binary value stored on an object: its content type and its bytes. */
interface RestactBinaryValue {
  contentType: string;
  data: Uint8Array;
}

/** The data of the object the verb is bound to, and of other objects the caller can reach. */
interface RestactObj {
  /** The concrete path of the object the verb is bound to, or null when it is not bound to one. */
  path(): string | null;
  /** Read a property of the bound object. Returns undefined if it is absent or not readable. */
  get(name: string): RestactValue | undefined;
  /** Read a property of another object. Returns undefined if it is absent or not readable. */
  getAt(path: string, name: string): RestactValue | undefined;
  /** Read several properties of one object in one call: an object without a prototype, with a property for each name `getAt` would give a value for. A name that is left out may be absent, hidden or reserved. More than 2048 names end the call with invalid-input, and values that are too large together end it with memory-limit, so ask for the names you need. Needs the object-get-many feature. */
  getManyAt(path: string, names: string[]): { [name: string]: RestactValue | undefined };
  /** The same with a limit for the bytes of each value, so that a large value cannot use up the verb's compute budget. Look at `tooLarge` before you take a missing value for one that is not set. */
  getManyAt(path: string, names: string[], options: { maxBytes: number }): RestactManyProperties;
  /** Read the bound object's binary value, or undefined when it has none. Throws memory-limit when it is over the script read limit; read it from a compiled verb. */
  getBytes(): RestactBinaryValue | undefined;
  /** Read another object's binary value, or undefined when it has none or is not readable. Throws memory-limit when it is over the script read limit. */
  getBytesAt(path: string): RestactBinaryValue | undefined;
  /** Write a property of the bound object. A string is stored as text and anything else as JSON. Throws invalid-input for undefined or null, which are not values; use remove. Throws if the caller may not write it. */
  set(name: string, value: RestactValue): void;
  /** Remove a property of the bound object. Removing an unset property succeeds. Throws if the caller may not remove it, and throws not-found when the bound object holds no data. */
  remove(name: string): void;
  /** Remove a property of another object. Throws not-found when no object is stored at `path`. Otherwise throws if the caller may not remove it; that error is not-found too when the caller may not read the object. */
  removeAt(path: string, name: string): void;
  /** `removeAt` with a comparison: throws precondition-failed when the value differs. `expected` null or left out means "not set yet", and `compare` names the property it is compared with, by default `name`. Needs the object-remove-if feature. */
  removeAtIf(path: string, name: string, expected?: RestactValue | null, compare?: string | null): void;
  /** Delete the bound object, as a data-plane DELETE by the caller would. Actions only. Throws not-found when no object is stored or the caller may not read it, forbidden when the caller may not delete it, and object-binding when a verb is bound to it under strict binding. */
  delete(): void;
  /** Delete another object by path, as `delete` does. Throws not-found when no object is stored at `path`. */
  deleteAt(path: string): void;
  /** Remove the bound object's binary value; its properties stay. Succeeds when it has none. Throws not-found when no object is stored or the caller may not read it. */
  removeBytes(): void;
  /** Remove another object's binary value, as `removeBytes` does. */
  removeBytesAt(path: string): void;
  /** Write a property of another object. Throws if the caller may not write it. */
  setAt(path: string, name: string, value: RestactValue): void;
  /** Write a property only if its current value is `expected`. Pass null for "not set yet". Throws precondition-failed otherwise. */
  setAtIf(path: string, name: string, value: RestactValue, expected: RestactValue | null | undefined): void;
  /** `setAt` that never creates: throws not-found when no object is stored at `path`. Needs the object-update feature. */
  updateAt(path: string, name: string, value: RestactValue): void;
  /** `setAtIf` on a stored object only: throws not-found when there is none, precondition-failed when the value differs. `compare` names the property `expected` is compared with, by default `name`. Needs the object-update feature. */
  updateAtIf(path: string, name: string, value: RestactValue, expected: RestactValue | null | undefined, compare?: string | null): void;
  /** Write the caller's real subject (not the value `subject()` returns) to a property of the bound object, without returning it. */
  setSubject(name: string): void;
  /** Write the caller's real subject (not the value `subject()` returns) to a property of another object, without returning it. */
  setSubjectAt(path: string, name: string): void;
  /** Read one page of objects under a path prefix, with the properties the caller can read. */
  query(...args: [] | [options: RestactQueryOptions]): RestactQueryPage;
  /** `query`, returning only the named properties of each row. A name that is not set or not readable is left out. Needs the verb-object-query-select feature. */
  querySelect(options: RestactQuerySelectOptions): RestactQueryPage;
  /** List the property, child and verb names of the bound object. */
  shape(): RestactShape;
  /** List the property, child and verb names of another object. */
  shapeAt(path: string): RestactShape;
}

/** The object-data capability. The verb needs the object grant. */
declare const obj: RestactObj;

/** A chat message sent to a model. */
interface RestactLlmMessage {
  /** The host refuses any other role. */
  role: "user" | "assistant";
  content: string;
}

/** A request for one model completion. */
interface RestactLlmRequest {
  /** Path of the connector object that names the model provider. */
  connector: string;
  /** A system prompt. */
  system?: string | null;
  /** The conversation so far. It needs at least one message. */
  messages: RestactLlmMessage[];
  /** A model name. It must be one the connector allows. */
  model?: string | null;
  /** The most tokens to generate. The host lowers it to its own ceiling. */
  maxOutputTokens?: number | null;
  /** Sampling temperature. */
  temperature?: number | null;
}

/** A model's answer, with the tokens it cost. */
interface RestactLlmCompletion {
  /** The model's reply. Treat it as untrusted text. */
  text: string;
  /** True when a non-text block of the provider's response was left out of `text`. */
  droppedContent: boolean;
  /** "end", "max-tokens", "stop-sequence" or "other". */
  stopReason: string;
  /** The model that answered. */
  model: string;
  usage: {
    inputTokens: number;
    outputTokens: number;
    cacheReadTokens: number;
    /** A cost estimate in millionths of a dollar. Null at meter tier 0, or when it does not fit 64 bits. */
    estimatedUsdMicros: number | null;
    /** How the cost was measured: 0, 1 or 2. */
    meterTier: number;
  };
}

/** The model capability. The verb needs the llm grant, and it cannot be a function. */
declare const llm: {
  /** Ask a model for one text completion through a connector. Throws if the call is refused. */
  complete(request: RestactLlmRequest): RestactLlmCompletion;
};

/** Who is calling. */
interface RestactCaller {
  /** The caller's id, or undefined when the caller is anonymous. */
  subject(): string | undefined;
  /** True when the caller has no credential. */
  isAnonymous(): boolean;
  /** The caller's roles. */
  roles(): string[];
  /** The caller's token scopes. */
  scopes(): string[];
  /** The caller's groups. */
  groups(): string[];
  /** One scalar claim from the caller's token, or undefined when it is not there. */
  claim(name: string): string | undefined;
  /** The principal the whole call tree runs for, or undefined when nobody is signed in. Ends the verb with `forbidden` when it was deployed without the invoker grant or may not ask here. */
  invoker(): string | undefined;
  /** `"delegated"` when a delegation bounds the call and the host does not disclose real identifiers, the actor's id on one that does, or undefined when no delegation applies. */
  actor(): string | undefined;
  /** Whether `subject()` and the invoker id are the caller's real ones or pairwise ones (one id per verb owner, shared by all of that owner's verbs). */
  subjectKind(): "real" | "pairwise";
}

/** The identity of the caller the verb runs as. It needs no grant. */
declare const caller: RestactCaller;

/** The line writer of log under the usual names, one per host log level. */
interface Console {
  /** Write one line at info level, formatted as log formats it. */
  log(...data: unknown[]): void;
  /** Write one line at info level, formatted as log formats it. */
  info(...data: unknown[]): void;
  /** Write one line at debug level, formatted as log formats it. */
  debug(...data: unknown[]): void;
  /** Write one line at warn level, formatted as log formats it. */
  warn(...data: unknown[]): void;
  /** Write one line at error level, formatted as log formats it. */
  error(...data: unknown[]): void;
}
declare var console: Console;

/** The request that started this call. A call that no HTTP request started sees a synthetic one. In a verb not deployed with http=true, any call of request or response, method() included, ends the call as a 500 trap. */
declare const request: {
  /** The method of the request, such as "GET" or "POST". */
  method(): string;
  /** The value of a request header the verb declared in request_headers, or null when the request lacks it. Throws for a name the verb did not declare. */
  header(name: string): string | null;
  /** The first value of a query parameter the verb declared in request_query, or null when the request lacks it. Throws for a name the verb did not declare. */
  query(name: string): string | null;
  /** Every value of a query parameter the verb declared in request_query, in the order sent; an empty array when the request lacks it. Throws for a name the verb did not declare. */
  queryAll(name: string): string[];
};

/** The verb's own HTTP response. Only a verb deployed with http=true may set it (any call otherwise ends the call as a 500 trap); a setter the host refuses throws and fails the call. */
declare const response: {
  /** Set the response status. A value that is not an integer from 0 to 65535 throws a TypeError, which the script may catch; the host refuses any other status outside its rules, and that refusal fails the call. */
  setStatus(status: number): void;
  /** Set a response header from the set the host allows. */
  setHeader(name: string, value: string): void;
  /** Set the content type, one of the types the verb declared. */
  setContentType(value: string): void;
};
