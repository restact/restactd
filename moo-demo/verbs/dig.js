// world:dig (action) — carve a new room and link it with a two-way exit.
// "dig north to The Cellar" -> new room "The Cellar", exit `north` from here to it,
// and a return exit back. Direction is the dobj; the new room name is the iobj.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var dir = (f.dobjStr || '').toString().trim().toLowerCase();
  var roomName = (f.iobjStr || '').toString().trim();
  if (!dir || !roomName) return out(['Usage: dig <direction> to <room name>   (e.g. dig north to The Cellar)']);
  var st = S();
  var here = roomOf(me, st);
  var back = { north: 'south', south: 'north', east: 'west', west: 'east',
    up: 'down', down: 'up', northeast: 'southwest', southwest: 'northeast',
    northwest: 'southeast', southeast: 'northwest', 'in': 'out', out: 'in' };
  var dname = DIRS[dir] || dir;
  var rname = back[dname] || 'back';
  var owner = playerName(me, st);
  var newRoom = nextId();
  st.objects[newRoom] = { name: roomName, description: 'A newly dug room. Describe it with: describe here as ...',
    parent: 'generic room', owner: owner, class: 'room', aliases: [] };
  var fwd = nextId();
  st.objects[fwd] = { name: dname, description: 'an exit leading ' + dname, parent: 'generic exit',
    owner: owner, class: 'exit', aliases: [dir, dname], source: String(here), dest: String(newRoom) };
  var rev = nextId();
  st.objects[rev] = { name: rname, description: 'an exit leading ' + rname, parent: 'generic exit',
    owner: owner, class: 'exit', aliases: [rname], source: String(newRoom), dest: String(here) };
  st.loc[fwd] = String(here);
  st.loc[rev] = String(newRoom);
  saveObjects(st.objects); saveLoc(st.loc);
  emit(here, 'dig', owner + ' opens an exit ' + dname + '.', me, owner);
  return out(['You dig ' + dname + ' to ' + roomName + ' (#' + newRoom + '), with a way back ' + rname + '.']);
}
