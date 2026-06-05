// registry:allocate (ACTION, POST) — bound to the fixed `registry` object. Hands
// out fresh object ids for create/dig: it bumps its OWN `next` counter (a
// self-write) and returns the new object path. `next` is an undeclared property,
// which on the VERB path is writable by any caller (the object-owner gate only
// applies to direct data-plane PUTs), so any connected player can allocate — then
// the client `PUT`s the new `moo/<id>` and becomes its first-writer/owner.
function invoke(input) {
  var n = parseInt(gp('next') || '1000', 10);
  sp('next', String(n + 1));
  return { ok: true, id: 'moo/' + n, num: n };
}
