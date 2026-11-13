using Workerd = import "/workerd/workerd.capnp";

# The listening address comes from the command line: workerd serve --socket-addr http=127.0.0.1:PORT.
const config :Workerd.Config = (
  services = [(name = "main", worker = .worker)],
  sockets = [(name = "http", http = (), service = "main")]
);

const worker :Workerd.Worker = (
  compatibilityDate = "2026-11-01",
  modules = [
    (name = "worker", esModule = embed "worker.mjs"),
    (name = "compiler/wasm_compiler.js", esModule = embed "../node/gen/compiler/wasm_compiler.js"),
    (name = "compiler/wasm_compiler.core.wasm", wasm = embed "../node/gen/compiler/wasm_compiler.core.wasm"),
    (name = "compiler/wasm_compiler.core2.wasm", wasm = embed "../node/gen/compiler/wasm_compiler.core2.wasm"),
    (name = "compiler/wasm_compiler.core3.wasm", wasm = embed "../node/gen/compiler/wasm_compiler.core3.wasm"),
    (name = "runner/wasm_runner.js", esModule = embed "../node/gen/runner/wasm_runner.js"),
    (name = "runner/wasm_runner.core.wasm", wasm = embed "../node/gen/runner/wasm_runner.core.wasm"),
    (name = "runner/wasm_runner.core2.wasm", wasm = embed "../node/gen/runner/wasm_runner.core2.wasm"),
    (name = "runner/wasm_runner.core3.wasm", wasm = embed "../node/gen/runner/wasm_runner.core3.wasm"),
  ],
);
