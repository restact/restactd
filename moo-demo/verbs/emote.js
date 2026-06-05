// world:emote (action) — pose an action ("emote waves" -> "Bob waves").
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var text = (f.rest != null ? f.rest : f.raw || '').toString().trim();
  if (!text) return out(['Emote what?']);
  var st = S();
  var room = roomOf(me, st), name = playerName(me, st);
  emit(room, 'emote', name + ' ' + text, me, name);
  return out([name + ' ' + text]);
}
