// Types for the web-platform globals the REST:ACT JavaScript runner provides to a verb script.
//
// Like restact.d.ts this is a script, not a module, and it is written for "lib": ["ES2023"] with "types": []: the
// runner is QuickJS with no DOM, so these declarations are the only source of these names. Declare them from here
// instead of pulling in lib.dom.d.ts, which would add names the runner does not have.
//
// The runner installs TextEncoder, TextDecoder, URL, URLSearchParams, structuredClone, crypto, navigator,
// reportError and self itself; atob, btoa, performance, queueMicrotask and DOMException come from the engine.
// A verb deployed before a runner gained a name keeps its old runner until it is redeployed, so feature-detect with
// typeof (for example typeof structuredClone === "function") where that matters.
//
// What is not here is not provided: fetch, timers, AbortController, Event, EventTarget, Blob, Headers, streams,
// Intl, Buffer and process, among others. docs/guides/javascript.md lists each with its reason.

/** Encodes a string as UTF-8. A lone surrogate becomes U+FFFD. */
declare class TextEncoder {
  constructor();
  /** Always "utf-8". */
  readonly encoding: string;
  encode(input?: string): Uint8Array;
  /** Writes whole code points only; `read` counts UTF-16 code units of the source. */
  encodeInto(source: string, destination: Uint8Array): { read: number; written: number };
}

/** Decodes UTF-8 only: any label other than a UTF-8 one throws RangeError. */
declare class TextDecoder {
  constructor(label?: string, options?: { fatal?: boolean; ignoreBOM?: boolean });
  /** Always "utf-8". */
  readonly encoding: string;
  readonly fatal: boolean;
  readonly ignoreBOM: boolean;
  decode(input?: ArrayBuffer | SharedArrayBuffer | ArrayBufferView, options?: { stream?: boolean }): string;
}

/** The WHATWG URL class. A host with non-ASCII characters throws TypeError (punycode "xn--" hosts work). */
declare class URL {
  constructor(url: string | URL, base?: string | URL);
  static canParse(url: string | URL, base?: string | URL): boolean;
  static parse(url: string | URL, base?: string | URL): URL | null;
  href: string;
  readonly origin: string;
  protocol: string;
  username: string;
  password: string;
  host: string;
  hostname: string;
  port: string;
  pathname: string;
  search: string;
  hash: string;
  readonly searchParams: URLSearchParams;
  toString(): string;
  toJSON(): string;
}

interface URLSearchParamsIterator<T> extends IterableIterator<T> {}

/** An application/x-www-form-urlencoded list of name and value pairs. */
declare class URLSearchParams {
  constructor(init?: string | URLSearchParams | Iterable<readonly [string, string]> | Record<string, string>);
  readonly size: number;
  append(name: string, value: string): void;
  delete(name: string, value?: string): void;
  get(name: string): string | null;
  getAll(name: string): string[];
  has(name: string, value?: string): boolean;
  set(name: string, value: string): void;
  sort(): void;
  toString(): string;
  forEach(callback: (value: string, key: string, parent: URLSearchParams) => void, thisArg?: unknown): void;
  keys(): URLSearchParamsIterator<string>;
  values(): URLSearchParamsIterator<string>;
  entries(): URLSearchParamsIterator<[string, string]>;
  [Symbol.iterator](): URLSearchParamsIterator<[string, string]>;
}

/**
 * Deep-copies a value, keeping cycles and shared references. Functions, symbols, proxies, promises, weak
 * collections and SharedArrayBuffer throw a DOMException named DataCloneError. Nothing can be transferred, so
 * `transfer` must be empty or left out.
 */
declare function structuredClone<T>(value: T, options?: { transfer?: Iterable<never> }): T;

/** Random bytes from the host's entropy source. There is no `subtle`. */
declare const crypto: {
  /** Fills the view and returns it. At most 65536 bytes; Float and DataView views throw TypeMismatchError. */
  getRandomValues<
    T extends
      | Int8Array
      | Uint8Array
      | Uint8ClampedArray
      | Int16Array
      | Uint16Array
      | Int32Array
      | Uint32Array
      | BigInt64Array
      | BigUint64Array,
  >(array: T): T;
  /** A version 4 UUID in lower case. */
  randomUUID(): `${string}-${string}-${string}-${string}-${string}`;
};

declare const navigator: { readonly userAgent: string };

/** Writes the value to the host log at error level, as console.error does. It never throws and dispatches no event. */
declare function reportError(error: unknown): void;

/** The global object, the same as globalThis. */
declare const self: typeof globalThis;

declare function atob(data: string): string;
declare function btoa(data: string): string;

declare const performance: {
  /** Milliseconds since the call started. */
  now(): number;
  readonly timeOrigin: number;
};

/** Queues a job that runs inside the call, before it answers. */
declare function queueMicrotask(callback: () => void): void;

declare class DOMException extends Error {
  constructor(message?: string, name?: string);
  readonly name: string;
  readonly message: string;
  readonly code: number;
  static readonly INVALID_CHARACTER_ERR: number;
  static readonly TYPE_MISMATCH_ERR: number;
  static readonly QUOTA_EXCEEDED_ERR: number;
  static readonly DATA_CLONE_ERR: number;
}
