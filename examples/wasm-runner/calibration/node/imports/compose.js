// The compose import: answers with the verb name and input, so a verb that calls it gets a reply.
const d = new TextDecoder();
export const invoke = (verb, input) => new TextEncoder().encode(`called:${verb}:${d.decode(input)}`);
