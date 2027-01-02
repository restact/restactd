// The pair on workerd: POST /compiler or /runner with a frame as the body; the answer is the output
// bytes (200) or a JSON error (422), with the instance's linear memory in a header. Every request
// gets a fresh instance, as a host must (ADR-0162 D2). Timing is taken by the caller over HTTP,
// because a Worker's clocks do not advance during synchronous execution.
import { instantiate as instCompiler } from './compiler/wasm_compiler.js';
import { instantiate as instRunner } from './runner/wasm_runner.js';
import cmain from './compiler/wasm_compiler.core.wasm';
import c2 from './compiler/wasm_compiler.core2.wasm';
import c3 from './compiler/wasm_compiler.core3.wasm';
import rmain from './runner/wasm_runner.core.wasm';
import r2 from './runner/wasm_runner.core2.wasm';
import r3 from './runner/wasm_runner.core3.wasm';

const refuse = (name) => () => { throw new Error(`calibration stub: ${name} was called`); };
const family = (iface, names) => Object.fromEntries(names.map((n) => [n, refuse(`${iface}.${n}`)]));
class Resource { constructor() { throw new Error('calibration stub: resource constructed'); } }
const resource = (...methods) => { const c = class extends Resource {}; for (const m of methods) c.prototype[m] = refuse(m); return c; };

// The compiler's stderr, kept to the host's 4 KiB capture, so a compile that outgrows its maximum surfaces its own trap
// (std writes its allocation-failure line here first) instead of a stub's throw.
const CAPTURE = 4096;
let stderrBytes = [];
class Stderr {
  checkWrite() { return BigInt(CAPTURE); }
  write(bytes) { stderrBytes.push(...bytes.subarray(0, Math.max(0, CAPTURE - stderrBytes.length))); }
  blockingWriteAndFlush(bytes) { this.write(bytes); }
  flush() {}
  blockingFlush() {}
}
const stderr = new Stderr();

const imports = {
  // Per-frame form: all the lent fuel comes back, and settle has no ledger to tell.
  'restactd:wasm-runner/fuel': {
    compose: (verb, input, lent) => ({ reply: { tag: 'ok', val: new TextEncoder().encode(`called:${verb}:${new TextDecoder().decode(input)}`) }, back: lent }),
    composeLimited: (verb, input, _limits, lent) => ({ reply: { tag: 'ok', val: new TextEncoder().encode(`called:${verb}:${new TextDecoder().decode(input)}`) }, back: lent }),
    settle: () => {},
  },
  'rest-act:plugin/host': { log: () => {}, ...family('host', ['apiRoot']) },
  'rest-act:plugin/event': family('event', ['publish', 'publishEphemeral']),
  'rest-act:plugin/identity': family('identity', ['actor', 'claim', 'groups', 'invoker', 'isAnonymous', 'roles', 'scopes', 'subject', 'subjectKind']),
  'rest-act:plugin/llm': family('llm', ['complete']),
  'rest-act:plugin/request': family('request', ['header', 'method', 'query', 'queryAll']),
  'rest-act:plugin/response': family('response', ['setContentType', 'setHeader', 'setStatus']),
  'rest-act:plugin/object': family('object', ['delete', 'deleteAt', 'get', 'getAt', 'getBytes', 'getBytesAt', 'getManyAt', 'path', 'query', 'querySelect', 'remove', 'removeAt', 'removeAtIf', 'removeBytes', 'removeBytesAt', 'set', 'setAt', 'setAtIf', 'setBytes', 'setBytesAt', 'setSubject', 'setSubjectAt', 'shape', 'shapeAt', 'updateAt', 'updateAtIf']),
  'wasi:cli/environment': { getEnvironment: () => [] },
  'wasi:cli/exit': {
    exit: (s) => { throw new Error(`exit ${JSON.stringify(s)}`); },
    // Rust 1.100's std imports exit-with-code beside exit.
    exitWithCode: (c) => { throw new Error(`exit ${c}`); },
  },
  'wasi:cli/stderr': { getStderr: () => stderr },
  'wasi:cli/stdin': { getStdin: refuse('getStdin') },
  'wasi:cli/stdout': { getStdout: refuse('getStdout') },
  'wasi:cli/terminal-input': { TerminalInput: resource() },
  'wasi:cli/terminal-output': { TerminalOutput: resource() },
  'wasi:cli/terminal-stderr': { getTerminalStderr: () => undefined },
  'wasi:cli/terminal-stdin': { getTerminalStdin: () => undefined },
  'wasi:cli/terminal-stdout': { getTerminalStdout: () => undefined },
  'wasi:clocks/monotonic-clock': { now: () => 0n, subscribeDuration: refuse('subscribeDuration') },
  'wasi:clocks/wall-clock': { now: () => ({ seconds: 0n, nanoseconds: 0 }) },
  'wasi:filesystem/preopens': { getDirectories: () => [] },
  'wasi:filesystem/types': { Descriptor: resource() },
  'wasi:io/error': { Error: resource() },
  'wasi:io/poll': { Pollable: resource(), poll: refuse('poll') },
  'wasi:io/streams': { InputStream: resource(), OutputStream: Stderr },
  'wasi:random/insecure': { getInsecureRandomBytes: (n) => new Uint8Array(Number(n)), getInsecureRandomU64: () => 0n },
  'wasi:random/insecure-seed': { insecureSeed: () => [0n, 0n] },
  'wasi:random/random': { getRandomBytes: (n) => crypto.getRandomValues(new Uint8Array(Number(n))), getRandomU64: () => 0n },
};

const cores = {
  compiler: { make: instCompiler, mods: { 'wasm_compiler.core.wasm': cmain, 'wasm_compiler.core2.wasm': c2, 'wasm_compiler.core3.wasm': c3 } },
  runner: { make: instRunner, mods: { 'wasm_runner.core.wasm': rmain, 'wasm_runner.core2.wasm': r2, 'wasm_runner.core3.wasm': r3 } },
};

function fresh(which) {
  const { make, mods } = cores[which];
  const instances = [];
  const inst = make((p) => mods[p], imports, (m, i) => { const x = new WebAssembly.Instance(m, i); instances.push(x); return x; });
  const linearBytes = () => instances.flatMap((c) => Object.values(c.exports)).filter((v) => v instanceof WebAssembly.Memory).reduce((a, m) => a + m.buffer.byteLength, 0);
  return { invoke: inst.invoke, linearBytes };
}

export default {
  async fetch(req) {
    const which = new URL(req.url).pathname.slice(1);
    if (!(which in cores)) return new Response('unknown', { status: 404 });
    const frame = new Uint8Array(await req.arrayBuffer());
    stderrBytes = [];
    const x = fresh(which);
    let status = 200, body;
    try { body = x.invoke(frame); } catch (e) { status = 422; body = JSON.stringify({ code: e.payload?.code, message: String(e.payload?.message ?? e).slice(0, 160), trap: e instanceof WebAssembly.RuntimeError && !e.payload, stderr: new TextDecoder().decode(new Uint8Array(stderrBytes)) }); }
    return new Response(body, { status, headers: { 'x-linear-bytes': String(x.linearBytes()) } });
  },
};
