// moo/{id}:recycle (ACTION, POST) — bound to moo/{id}, deployed with exec=owner.
// An ADMIN verb: the verb policy restricts EXECUTE to the verb's owner (the wizard
// who deployed it), so a non-wizard caller is refused with 403 by the host BEFORE
// the code runs — a verb-level authorization showcase distinct from the per-object
// ownership (data-plane) and role-based property ACLs (meta) used elsewhere. It
// tombstones the object by clearing its self-owned fields.
function invoke(input) {
  var nm = gp('name') || 'the object';
  sp('class', 'recycled');
  sp('description', 'A faint outline where ' + nm + ' used to be.');
  sp('location', '');
  return { ok: true, lines: ['You recycle ' + nm + '.'] };
}
