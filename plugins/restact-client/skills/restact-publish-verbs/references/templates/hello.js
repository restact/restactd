// hello — a FUNCTION (invoked with GET): pure, no side effects, cacheable.
//
// `invoke` is the entry point: the host calls it with the request input as a
// string, and its return value becomes the response body. The script is stored
// as-is and interpreted server-side by the shared QuickJS runner — there is no
// build step.
function invoke(input) {
  return `Hello, ${input && input.length ? input : "world"}!`;
}
