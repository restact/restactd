// fixture: a direct innerHTML assignment — always a violation, no waiver exists for this token.
export function render(el, x) {
  el.innerHTML = x;
}
