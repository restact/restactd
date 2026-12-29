// The fuel import, in per-frame form: a compose, limited or not, answers with the verb name and input, hands back all it was
// lent, and settle has nothing to account to, so the measurements are of one frame at a time. A result
// nested in a record is a tagged value, which keeps the fuel handed back on the error path too. A stub for measuring:
// it applies no limits, which a host may not do.
const d = new TextDecoder();
export const compose = (verb, input, lent) => ({ reply: { tag: 'ok', val: new TextEncoder().encode(`called:${verb}:${d.decode(input)}`) }, back: lent });
export const composeLimited = (verb, input, _limits, lent) => compose(verb, input, lent);
// The fuel the last frame did not use, which the bulk items read to learn what a frame was charged.
export const settled = { left: null };
export const settle = (left) => { settled.left = left; };
