// world:page (action) — send a private message to another player anywhere.
// "page Bob with dinner?" The recipient sees it as a `page` event tagged to them
// in their current room log (the client only surfaces page events addressed to it).
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var targetStr = (f.dobjStr || '').toString().trim();
  var text = (f.iobjStr != null ? f.iobjStr : '').toString().trim();
  if (!targetStr || !text) return out(['Usage: page <player> with <message>']);
  var st = S();
  var id = (f.dobj != null) ? f.dobj : resolveRef(targetStr, me, st);
  if (!id || !st.objects[id] || st.objects[id].class !== 'player') return out(['No such player.']);
  var room = roomOf(id, st), fromName = playerName(me, st);
  emit(room, 'page', fromName + ' pages you: ' + text, id, fromName);
  return out(['You page ' + st.objects[id].name + ': ' + text]);
}
