// give (ACTION, POST) — bound to the THING prototype (moo/thing). The other half
// of the `verb dobj prep iobj` grammar: "give <thing> to <player>". A SELF-WRITE
// of the thing's `location` to the recipient's player object — like take, but the
// new holder is someone else. The verb verifies (ambient identity + get-at) that
// the caller is holding the thing and the recipient is a player in the same room,
// then hands it over and narrates via the shared events:post.
function invoke(input) {
  var me = sub();
  if (!me) return { ok: false, lines: ['You must be connected.'] };
  if (gp('class') !== 'thing') return { ok: false, lines: ["You can't give that."] };
  if (gp('location') !== ppath(me)) return { ok: false, lines: ["You aren't holding that."] };
  var to = String(input || '').trim();
  if (!to) return { ok: false, lines: ['Give it to whom?'] };
  var rname = at(to, 'name');
  if (!rname || at(to, 'class') !== 'player') return { ok: false, lines: ["They aren't here."] };
  var here = myRoom(me);
  if (at(to, 'location') !== here) return { ok: false, lines: [rname + " isn't here."] };
  var nm = gp('name') || 'something';
  sp('location', to); // self-write: thing -> recipient's inventory
  post(here, 'system', nameOf(ppath(me)) + ' gives ' + nm + ' to ' + rname + '.');
  return { ok: true, lines: ['You give ' + nm + ' to ' + rname + '.'] };
}
