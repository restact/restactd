// Types for the globals the REST:ACT JavaScript runner installs into a verb script.
//
// This file is a script, not a module (it has no import or export), so the declarations below are
// global. The runner is QuickJS: there is no DOM and no Node, so build the project with
// "lib": ["ES2020"] and "types": [] to avoid clashes with the console and fetch types of other
// environments.
//
// Property values and verb input are strings. Pass numbers and objects through String() or
// JSON.stringify() and read them back with Number() or JSON.parse().
//
// A call the host refuses throws an Error. The refusal's code (for example "forbidden" or
// "precondition-failed") is in the message between two \u0001 characters; see
// docs/authoring-verbs.md for a helper that extracts it.
//
// The script defines the entry point itself: function invoke(input: string): string | object | null.
// It is not declared here, so your own definition does not collide with it.

/** Write one line to the host log at info level. */
declare function log(message: string): void;

/** Call another verb by path and name, such as "docs/a:summarize", and return its output text. */
declare function compose(verb: string, input?: string): string;

/** Publish an event on a topic. The verb needs the event grant. `data` is sent as text. */
declare function publish(topic: string, name: string, data?: string): void;

/** The names of the properties, children and verbs of one object. */
interface RestactShape {
  /** Names of the object's stored properties that the caller can read. */
  properties: string[];
  /** Names of the object's child objects. */
  children: string[];
  /** Names of the verbs bound to the object. */
  verbs: string[];
}

/** Options for obj.query. Every field is optional. */
interface RestactQueryOptions {
  /** Path prefix to search under. The default is the whole store. */
  prefix?: string;
  /** Property to sort by. The default is path order. */
  orderBy?: string;
  /** Sort from high to low. The default is false. */
  descending?: boolean;
  /** Keep only objects whose property `key` equals `value`. */
  predicate?: { key: string; value: string };
  /** Page size. The host caps it, and 0 or omitted means that cap. */
  limit?: number;
  /** The cursor from the previous page. Pass back exactly what you were given. */
  cursor?: RestactQueryCursor;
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
  properties: { [name: string]: string };
  /** The value of the orderBy property for this row. */
  orderValue: string;
}

/** One page of query results. */
interface RestactQueryPage {
  objects: RestactQueryRow[];
  /** The cursor for the next page, or null when there are no more rows. */
  cursor: RestactQueryCursor | null;
}

/** The data of the object the verb is bound to, and of other objects the caller can reach. */
interface RestactObj {
  /** The concrete path of the object the verb is bound to, or null when it is not bound to one. */
  path(): string | null;
  /** Read a property of the bound object. Returns undefined if it is absent or not readable. */
  get(name: string): string | undefined;
  /** Read a property of another object. Returns undefined if it is absent or not readable. */
  getAt(path: string, name: string): string | undefined;
  /** Write a property of the bound object. Throws if the caller may not write it. */
  set(name: string, value: string): void;
  /** Write a property of another object. Throws if the caller may not write it. */
  setAt(path: string, name: string, value: string): void;
  /** Write a property only if its current value is `expected`. Pass null for "not set yet". Throws precondition-failed otherwise. */
  setAtIf(path: string, name: string, value: string, expected: string | null | undefined): void;
  /** Read one page of objects under a path prefix, with the properties the caller can read. */
  query(options?: RestactQueryOptions): RestactQueryPage;
  /** List the property, child and verb names of the bound object. */
  shape(): RestactShape;
  /** List the property, child and verb names of another object. */
  shapeAt(path: string): RestactShape;
}

/** The object-data capability. The verb needs the object grant. */
declare const obj: RestactObj;

/** A chat message sent to a model. */
interface RestactLlmMessage {
  /** "user" or "assistant". */
  role: string;
  content: string;
}

/** A request for one model completion. */
interface RestactLlmRequest {
  /** Path of the connector object that names the model provider. */
  connector: string;
  /** A system prompt. */
  system?: string;
  /** The conversation so far. It needs at least one message. */
  messages: RestactLlmMessage[];
  /** A model name. It must be one the connector allows. */
  model?: string;
  /** The most tokens to generate. The host lowers it to its own ceiling. */
  maxOutputTokens?: number;
  /** Sampling temperature. */
  temperature?: number;
}

/** A model's answer, with the tokens it cost. */
interface RestactLlmCompletion {
  /** The model's reply. Treat it as untrusted text. */
  text: string;
  /** "end", "max-tokens", "stop-sequence" or "other". */
  stopReason: string;
  /** The model that answered. */
  model: string;
  usage: {
    inputTokens: number;
    outputTokens: number;
    cacheReadTokens: number;
    /** A cost estimate in millionths of a dollar, or null when the connector has no pricing. */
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
  /** The principal the whole call tree runs for. Undefined unless the verb was deployed with the invoker grant. */
  invoker(): string | undefined;
  /** The id of the delegated actor, or undefined when no delegation applies. */
  actor(): string | undefined;
}

/** The identity of the caller the verb runs as. It needs no grant. */
declare const caller: RestactCaller;

/** The same line writer as log, under the usual name. */
declare const console: { log(message: string): void };
