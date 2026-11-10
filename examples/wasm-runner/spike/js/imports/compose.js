const d = new TextDecoder();
export const invoke = (verb, input) => new TextEncoder().encode(`called:${verb}:${d.decode(input)}`);
