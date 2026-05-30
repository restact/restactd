// counter — an ACTION (invoked with POST): it has a side effect.
// It reads the `count` attribute on its target object, increments it, writes
// it back, and returns the new value. Deployed at `counters/{id}:increment`,
// each object (counters/42, counters/99, …) keeps its own independent count.
import { reply, attr, setAttr } from "./act";

export function act_invoke(): void {
  const current = attr("count");          // null on the very first call
  const n = (current ? I32.parseInt(current) : 0) + 1;
  setAttr("count", n.toString());
  reply('{"count":' + n.toString() + "}");
}
