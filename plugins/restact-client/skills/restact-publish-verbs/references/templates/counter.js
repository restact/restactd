// counter — an ACTION (invoked with POST): it has a side effect.
//
// It reads the `count` property of the object it is bound to, increments it,
// writes it back, and returns the new value as JSON. `obj.get(name)` returns
// undefined when the property is unset (so the parseInt below falls back to 0);
// `obj.set(name, value)` is persisted only if the whole invocation succeeds.
// Host capabilities (obj, compose, log) are gated by the verb's grants + ACLs,
// exactly as for a wasm verb.
//
// The same source backs the "global counter" example, where `count` is declared
// a shared property (one value across every object under the definition).
function invoke(input) {
  const n = (parseInt(obj.get("count"), 10) || 0) + 1;
  obj.set("count", String(n));
  return JSON.stringify({ count: n });
}
