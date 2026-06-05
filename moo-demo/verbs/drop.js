// drop (ACTION, POST) — bound to the THING at moo/{id}. The inverse of take: the
// thing sets its OWN `location` back to the caller's current room (a self-write).
// Refuses unless the caller is actually holding it.
function invoke(input) {
  var me = sub();
  if (!me) return { ok: false, lines: ['You must be connected to drop things.'] };
  if (gp('location') !== ppath(me)) return { ok: false, lines: ["You aren't holding that."] };
  var here = myRoom(me);
  if (!here) return { ok: false, lines: ['You are nowhere to drop it.'] };
  var nm = gp('name') || 'something';
  sp('location', here);                            // self-write: thing -> the room
  post(here, 'system', (nameOf(ppath(me))) + ' drops ' + nm + '.');
  return { ok: true, lines: ['You drop ' + nm + '.'] };
}
