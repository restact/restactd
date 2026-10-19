// fixture: a direct outerHTML assignment — always a violation.
export function render(el, x) {
  el.outerHTML = x;
}
