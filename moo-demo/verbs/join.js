// world:join (action) — connect the current bearer subject as a player.
// Idempotent: an existing subject reconnects to its player; a new subject mints a
// fresh player object parented on $player and spawns at the world's `spawn` room.
// The client calls this once on login; not part of the parser allowlist.
function invoke(input) {
  var sub = subject();
  if (!sub) return JSON.stringify({ error: 'anonymous', lines: ['Sign in to enter the world.'] });
  var f = frame(input);
  var st = S();
  var spawn = obj.get('spawn') || obj.get('firstRoom') || '0';
  var rec = st.players[sub];
  var id, name;
  if (rec) {
    id = String(rec.id);
    name = st.objects[id] ? st.objects[id].name : (rec.name || sub);
    if (!st.loc[id]) st.loc[id] = spawn;
  } else {
    id = nextId();
    name = (f.name || f.raw || sub).toString().trim() || sub;
    st.objects[id] = { name: name, description: 'A new arrival, still getting their bearings.',
      parent: 'generic player', owner: name, class: 'player', aliases: [] };
    st.loc[id] = spawn;
  }
  st.players[sub] = { id: id, name: name, seen: curSeq() + 1 };
  saveObjects(st.objects); saveLoc(st.loc); savePlayers(st.players);
  var room = st.loc[id];
  emit(room, 'arrive', name + ' has connected.', id, name);
  var fresh = S();
  var lines = ['Welcome, ' + name + '.', ''].concat(renderRoom(room, id, fresh));
  return out(lines, { me: id, name: name, room: room });
}
