// world:get (action) — pick up a thing from the current room into inventory.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var st = S();
  var room = roomOf(me, st);
  var id = (f.dobj != null) ? f.dobj : resolveRef(f.dobjStr || f.rest || f.raw, me, st);
  if (!id || roomOf(id, st) !== String(room)) return out(["You don't see that here."]);
  var o = st.objects[id];
  if (o.class === 'exit' || o.class === 'room') return out(["You can't take that."]);
  if (o.class === 'player') return out(['You can\'t pick up ' + o.name + '!']);
  var name = playerName(me, st);
  st.loc[id] = String(me);
  saveLoc(st.loc);
  emit(room, 'get', name + ' picks up ' + o.name + '.', me, name);
  return out(['You take ' + o.name + '.']);
}
