import { environment, exit, stderr, stdin, stdout, terminalInput, terminalOutput, terminalStderr, terminalStdin, terminalStdout } from '@bytecodealliance/preview2-shim/cli';
import { monotonicClock, wallClock } from '@bytecodealliance/preview2-shim/clocks';
import { preopens, types } from '@bytecodealliance/preview2-shim/filesystem';
import { error, poll, streams } from '@bytecodealliance/preview2-shim/io';
import { insecureSeed } from '@bytecodealliance/preview2-shim/random';
const d = new TextDecoder(), e = new TextEncoder();
export const logs = [];
export const imports = {
  './imports.js': {
    log: (level, message) => { logs.push(`${level}:${message}`); },
    invoke: (verb, input) => e.encode(`called:${verb}:${d.decode(input)}`),
  },
  'wasi:cli/environment': environment, 'wasi:cli/exit': exit, 'wasi:cli/stderr': stderr, 'wasi:cli/stdin': stdin,
  'wasi:cli/stdout': stdout, 'wasi:cli/terminal-input': terminalInput, 'wasi:cli/terminal-output': terminalOutput,
  'wasi:cli/terminal-stderr': terminalStderr, 'wasi:cli/terminal-stdin': terminalStdin, 'wasi:cli/terminal-stdout': terminalStdout,
  'wasi:clocks/monotonic-clock': monotonicClock, 'wasi:clocks/wall-clock': wallClock,
  'wasi:filesystem/preopens': preopens, 'wasi:filesystem/types': types,
  'wasi:io/error': error, 'wasi:io/poll': poll, 'wasi:io/streams': streams,
  'wasi:random/insecure-seed': insecureSeed,
};
export const frame = (mode, comp, text = new Uint8Array()) => {
  const f = new Uint8Array(7 + comp.length + text.length);
  f.set([0x52, 0x41, mode]); new DataView(f.buffer).setUint32(3, comp.length, true);
  f.set(comp, 7); f.set(text, 7 + comp.length); return f;
};
