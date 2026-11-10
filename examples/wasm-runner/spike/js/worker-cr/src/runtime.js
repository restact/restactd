import { instantiate } from '../../rt-async/wasm_runner_rt.js';
import m1 from '../../rt-async/wasm_runner_rt.core.wasm';
import m2 from '../../rt-async/wasm_runner_rt.core2.wasm';
import m3 from '../../rt-async/wasm_runner_rt.core3.wasm';
import { imports } from './common.js';
const mods = { 'wasm_runner_rt.core.wasm': m1, 'wasm_runner_rt.core2.wasm': m2, 'wasm_runner_rt.core3.wasm': m3 };
let inst;
export default async () => (inst ??= await instantiate((p) => mods[p], imports));
