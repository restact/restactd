// Transpiles the pair with jco into gen/ and records the sha256s of the bytes it transpiled, so the Node and
// workerd drivers report the pair they measured. The pair is WASM_RUNNER_PAIR_DIR (a path relative to the
// repository root, or absolute), else the local build.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../../../..');
const dir = process.env.WASM_RUNNER_PAIR_DIR ? resolve(root, process.env.WASM_RUNNER_PAIR_DIR) : resolve(here, '../../target/wasm-runner');
const sha = (f) => createHash('sha256').update(readFileSync(join(dir, f))).digest('hex');
const pair = { compiler: sha('wasm_compiler.wasm'), runner: sha('wasm_runner.wasm') };
const jco = join(here, 'node_modules/.bin/jco');
for (const [which, out] of [['compiler', 'gen/compiler'], ['runner', 'gen/runner']]) {
  execFileSync(jco, ['transpile', join(dir, `wasm_${which}.wasm`), '-o', join(here, out), '--name', `wasm_${which}`, '--no-typescript', '-I', 'sync', '-q'], { stdio: 'inherit' });
}
mkdirSync(join(here, 'gen'), { recursive: true });
writeFileSync(join(here, 'gen/PAIR.json'), JSON.stringify(pair, null, 2) + '\n');
console.error(`transpiled ${dir}: compiler ${pair.compiler.slice(0, 12)}, runner ${pair.runner.slice(0, 12)}`);
