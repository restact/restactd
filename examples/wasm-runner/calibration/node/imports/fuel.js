// The fuel import, in per-frame form: a compose answers with the verb name and input, hands back all it was
// lent, and settle has nothing to account to, so the measurements are of one frame at a time. A result
// nested in a record is a tagged value, which keeps the fuel handed back on the error path too.
const d = new TextDecoder();
export const compose = (verb, input, lent) => ({ reply: { tag: 'ok', val: new TextEncoder().encode(`called:${verb}:${d.decode(input)}`) }, back: lent });
export const settle = () => {};
