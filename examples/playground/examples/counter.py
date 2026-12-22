# counter — an ACTION (invoked with POST): it has a side effect.
#
# It reads the `count` property of the object it is bound to, increments it,
# writes it back, and returns the new value. `obj.get(name)` returns None when
# the property is unset (so the int() below falls back to 0); `obj.set(name,
# value)` is persisted only if the whole invocation succeeds. Returning a dict
# sends it as JSON — the runner serializes any dict/list/number return.
# Host capabilities (obj, compose, log) are gated by the verb's grants + ACLs,
# exactly as for a wasm verb.
#
# The same source backs the "global counter" example, where `count` is declared
# a shared property (one value across every object under the definition).
def invoke(input):
    n = int(obj.get("count") or 0) + 1
    obj.set("count", str(n))
    return {"count": n}
