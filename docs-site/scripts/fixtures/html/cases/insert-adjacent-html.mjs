// fixture: insertAdjacentHTML — always a violation.
export function render(el, x) {
  el.insertAdjacentHTML("beforeend", x);
}
