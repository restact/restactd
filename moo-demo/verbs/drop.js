// world:drop (action) — drop a carried thing into the current room.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var st = S();
  var id = (f.dobj != null) ? f.dobj : resolveRef(f.dobjStr || f.rest || f.raw, me, st);
  if (!id || roomOf(id, st) !== String(me)) return out(["You aren't carrying that."]);
  var o = st.objects[id], room = roomOf(me, st), name = playerName(me, st);
  st.loc[id] = String(room);
  saveLoc(st.loc);
  emit(room, 'drop', name + ' drops ' + o.name + '.', me, name);
  return out(['You drop ' + o.name + '.']);
}
