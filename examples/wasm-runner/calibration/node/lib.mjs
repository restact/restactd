// Loads a jco-transpiled component of the pair and gives every frame a fresh instance, as a host
// must (ADR-0162 D2). Written for Node 22.
import { readFileSync, readdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { environment, exit, stderr, stdin, stdout, terminalInput, terminalOutput, terminalStderr, terminalStdin, terminalStdout } from '@bytecodealliance/preview2-shim/cli';
import { monotonicClock, wallClock } from '@bytecodealliance/preview2-shim/clocks';
import { preopens, types } from '@bytecodealliance/preview2-shim/filesystem';
import { error, poll, streams } from '@bytecodealliance/preview2-shim/io';
import { insecure, insecureSeed, random } from '@bytecodealliance/preview2-shim/random';
import * as compose from './imports/compose.js';
import * as host from './imports/host.js';
import * as stubs from './imports/unstubbed.js';

export const here = dirname(fileURLToPath(import.meta.url));

export const imports = {
  'rest-act:plugin/compose': compose, 'rest-act:plugin/host': host, 'rest-act:plugin/event': stubs.event,
  'rest-act:plugin/identity': stubs.identity, 'rest-act:plugin/llm': stubs.llm, 'rest-act:plugin/object': stubs.object,
  'wasi:cli/environment': environment, 'wasi:cli/exit': exit, 'wasi:cli/stderr': stderr, 'wasi:cli/stdin': stdin, 'wasi:cli/stdout': stdout,
  'wasi:cli/terminal-input': terminalInput, 'wasi:cli/terminal-output': terminalOutput, 'wasi:cli/terminal-stderr': terminalStderr,
  'wasi:cli/terminal-stdin': terminalStdin, 'wasi:cli/terminal-stdout': terminalStdout,
  'wasi:clocks/monotonic-clock': monotonicClock, 'wasi:clocks/wall-clock': wallClock,
  'wasi:filesystem/preopens': preopens, 'wasi:filesystem/types': types,
  'wasi:io/error': error, 'wasi:io/poll': poll, 'wasi:io/streams': streams,
  'wasi:random/insecure': insecure, 'wasi:random/insecure-seed': insecureSeed, 'wasi:random/random': random,
};

/** `which` is `compiler` or `runner`: the directory `npm run transpile` wrote under `gen/`. */
export async function load(which) {
  const dir = join(here, 'gen', which);
  const mod = await import(join(dir, `wasm_${which}.js`));
  const modules = {};
  const t = performance.now();
  for (const f of readdirSync(dir).filter((n) => n.endsWith('.wasm'))) modules[f] = await WebAssembly.compile(readFileSync(join(dir, f)));
  const compileMs = performance.now() - t;
  return {
    compileMs,
    /** A fresh instance: `invoke(frame)` and `linearBytes()`, the sum of its core memories (which never shrink). */
    fresh() {
      const cores = [];
      const inst = mod.instantiate((p) => modules[p], imports, (m, i) => { const x = new WebAssembly.Instance(m, i); cores.push(x); return x; });
      const linearBytes = () => cores.flatMap((c) => Object.values(c.exports)).filter((v) => v instanceof WebAssembly.Memory).reduce((a, m) => a + m.buffer.byteLength, 0);
      return { invoke: inst.invoke, linearBytes };
    },
  };
}

export const MODE_RUN = 1, MODE_VALIDATE = 2;
export const MIB = 1024 * 1024;

/** `magic | mode | u32 LE n | script | input`. */
export function frame(mode, script, input = new Uint8Array()) {
  const f = new Uint8Array(7 + script.length + input.length);
  f.set([0x52, 0x41, mode]);
  new DataView(f.buffer).setUint32(3, script.length, true);
  f.set(script, 7);
  f.set(input, 7 + script.length);
  return f;
}

/** version, three reserved bytes, expected sha256, fuel, memory; then the artifact. */
export function runScript(artifact, { sha256, fuel = 10_000_000_000n, memory = 64n * 1024n * 1024n, version = 1 }) {
  const h = new Uint8Array(52 + artifact.length);
  h[0] = version;
  h.set(sha256, 4);
  new DataView(h.buffer).setBigUint64(36, BigInt(fuel), true);
  new DataView(h.buffer).setBigUint64(44, BigInt(memory), true);
  h.set(artifact, 52);
  return h;
}

/** Parses VALIDATE's answer: version, sha256, the import list, the function list, artifact. */
export function parseEnvelope(b) {
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  let at = 1 + 32;
  for (let list = 0; list < 2; list++) {
    const n = dv.getUint32(at, true);
    at += 4;
    for (let i = 0; i < n; i++) at += 2 + dv.getUint16(at, true);
  }
  return { sha256: b.subarray(1, 33), artifact: b.subarray(at) };
}
