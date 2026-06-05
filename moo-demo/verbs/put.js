// put (ACTION, POST) — bound to the THING prototype (moo/thing). Implements the
// full LambdaMOO `verb dobj prep iobj` grammar: "put <thing> in <container>".
// Picking the container up is a SELF-WRITE of the thing's own `location` to the
// container's path. The container is supplied as input (its object path); the verb
// reasons about a SECOND object with get-at (read-only), checks the caller can
// reach both the thing and the container (ambient identity + the room/inventory),
// then re-homes the thing — multi-object logic still obeying the self-write rule.
function invoke(input) {
  var me = sub();
  if (!me) return { ok: false, lines: ['You must be connected.'] };
  if (gp('class') !== 'thing') return { ok: false, lines: ["You can't put that anywhere."] };
  var dest = String(input || '').trim();
  if (!dest) return { ok: false, lines: ['Put it in what?'] };
  var here = myRoom(me),
    mine = ppath(me),
    loc = gp('location');
  if (loc !== here && loc !== mine) return { ok: false, lines: ["You can't reach that."] };
  // Inspect the destination via get-at (a second object, read-only).
  var cname = at(dest, 'name');
  if (!cname) return { ok: false, lines: ["You don't see that container."] };
  var cloc = at(dest, 'location');
  if (cloc !== here && cloc !== mine) return { ok: false, lines: [cname + " isn't here."] };
  var nm = gp('name') || 'something';
  sp('location', dest); // self-write: thing -> inside the container
  post(here, 'system', nameOf(mine) + ' puts ' + nm + ' in ' + cname + '.');
  return { ok: true, lines: ['You put ' + nm + ' in ' + cname + '.'] };
}
