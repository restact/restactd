// world:say (action) — speak aloud in the current room. Everyone present sees it
// via the room log; the speaker gets a confirmation line.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var text = (f.rest != null ? f.rest : f.raw || '').toString().trim();
  if (!text) return out(['Say what?']);
  var st = S();
  var room = roomOf(me, st), name = playerName(me, st);
  emit(room, 'say', name + ' says, "' + text + '"', me, name);
  return out(['You say, "' + text + '"']);
}
