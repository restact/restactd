// go (ACTION, POST) — bound to the PLAYER at moo/u/{id}. Moving is a SELF-WRITE:
// the player sets its OWN `location`. Two authorization checks happen IN the verb,
// using the ambient identity capability (ADR-0027), because the verb path does not
// auto-gate undeclared writes by object-owner:
//   1. caller must own this player object (caller.subject() == stored `subject`),
//      so you cannot move another player by POSTing to their object.
//   2. the destination is read from the EXIT's server-side `dest` (via get-at),
//      and the exit must lead out of the room you are in — so you can only follow
//      real exits, never teleport to an arbitrary room id supplied by the client.
// Input is the exit's object path (e.g. "moo/exit/1003"); the client resolves the
// direction word -> exit path with `GET /v1?filter=location=<room>` first.
function invoke(input) {
  var me = sub();
  if (!me) return { ok: false, lines: ['You must be connected to move.'] };
  var owner = gp('subject');
  if (owner && owner !== me) return { ok: false, lines: ['You can only move yourself.'] };
  var exit = String(input || '').trim();
  if (!exit) return { ok: false, lines: ['Go where?'] };
  var from = gp('location');
  var esrc = at(exit, 'source');
  var edest = at(exit, 'dest');
  if (!edest || (esrc && esrc !== from)) return { ok: false, lines: ["You can't go that way."] };
  var dir = at(exit, 'name') || 'away';
  sp('location', edest);                           // self-write: player -> destination
  // The HOST stays general — it knows nothing about rooms or movement. Presence is
  // a DEMO concern, re-expressed with the general `event.publish` capability: we
  // announce a departure on the OLD room's topic and an arrival on the NEW one, and
  // every client tailing those rooms receives it over SSE (no polling). The host's
  // own general `onChange` hook still fires on the player object's self-write, but
  // the room-facing presence below is what makes movement visible to others.
  var mep = ppath(me);
  try { if (from) publish(from, 'onLeave', JSON.stringify({ who: mep, subject: me })); } catch (e) {}
  try { publish(edest, 'onEnter', JSON.stringify({ who: mep, subject: me })); } catch (e) {}
  return { ok: true, to: edest, lines: ['You go ' + dir + '.'] };
}
