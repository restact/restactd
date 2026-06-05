// world:go (action) — move the actor through an exit in the current room.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var dir = (f.dobjStr || f.rest || f.raw || '').toString().trim().toLowerCase();
  if (!dir) return out(['Go where?']);
  var st = S();
  var room = roomOf(me, st);
  var exitId = findExit(room, dir, st);
  if (!exitId) return out(["You can't go that way."]);
  var ex = st.objects[exitId];
  if (!ex.dest || !st.objects[ex.dest]) return out(['That exit leads nowhere (yet).']);
  var name = playerName(me, st);
  emit(room, 'leave', name + ' leaves ' + (DIRS[dir] || dir) + '.', me, name);
  st.loc[me] = String(ex.dest);
  saveLoc(st.loc);
  emit(ex.dest, 'arrive', name + ' arrives.', me, name);
  var fresh = S();
  return out(renderRoom(ex.dest, me, fresh), { room: String(ex.dest) });
}
