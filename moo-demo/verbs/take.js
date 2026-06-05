// take (ACTION, POST) — bound to the THING at moo/{id}. Picking something up is a
// SELF-WRITE: the thing sets its OWN `location` to the caller's player object. The
// thing is not owned by the caller, but the gated object capability lets a verb
// write its own bound object's data (ADR-0023) — so no cross-object write and no
// privilege escalation. Announces the pickup to the room by composing events:post.
function invoke(input) {
  var me = sub();
  if (!me) return { ok: false, lines: ['You must be connected to take things.'] };
  if (gp('class') !== 'thing') return { ok: false, lines: ["You can't pick that up."] };
  var here = myRoom(me);
  var loc = gp('location');
  if (loc !== here) return { ok: false, lines: ["That isn't here."] };
  var nm = gp('name') || 'something';
  sp('location', ppath(me));                       // self-write: thing -> my inventory
  post(here, 'system', (nameOf(ppath(me))) + ' picks up ' + nm + '.');
  return { ok: true, lines: ['You take ' + nm + '.'] };
}
