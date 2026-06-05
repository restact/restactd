// registry:allocate (ACTION, POST) — bound to the fixed `registry` object. Hands
// out a fresh object NUMBER for create/dig: it bumps its OWN `next` counter (a
// self-write) and returns the number. `next` is an undeclared property, which on
// the VERB path is writable by any caller (the object-owner gate only applies to
// direct data-plane PUTs), so any connected player can allocate — then the client
// builds the prototype-qualified path (`moo/thing/<num>`, `moo/room/<num>`,
// `moo/exit/<num>`) and `PUT`s it, becoming its first-writer/owner. The path
// prefix is the CLIENT's choice because the prototype subtree (which selects the
// inherited verbs/properties) depends on the kind of object being created.
function invoke(input) {
  var n = parseInt(gp('next') || '1000', 10);
  sp('next', String(n + 1));
  return { ok: true, num: n, id: 'moo/' + n };
}
