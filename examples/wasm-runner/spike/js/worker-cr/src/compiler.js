import { instantiate } from '../../c-async/wasm_runner.js';
import m1 from '../../c-async/wasm_runner.core.wasm';
import m2 from '../../c-async/wasm_runner.core2.wasm';
import m3 from '../../c-async/wasm_runner.core3.wasm';
import { imports } from './common.js';
const mods = { 'wasm_runner.core.wasm': m1, 'wasm_runner.core2.wasm': m2, 'wasm_runner.core3.wasm': m3 };
let inst;
export default async () => (inst ??= await instantiate((p) => mods[p], imports));
