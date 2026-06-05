// world:create (action) — make a new thing parented on $thing, placed in the
// actor's current room. "create a brass lantern" -> names it "a brass lantern".
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var name = (f.rest != null ? f.rest : f.raw || '').toString().trim();
  if (!name) return out(['Create what? (try: create a brass lantern)']);
  var st = S();
  var room = roomOf(me, st);
  var id = nextId();
  st.objects[id] = { name: name, description: 'You see nothing special about ' + name + '.',
    parent: 'generic thing', owner: playerName(me, st), class: 'thing', aliases: [] };
  st.loc[id] = String(room);
  saveObjects(st.objects); saveLoc(st.loc);
  emit(room, 'create', playerName(me, st) + ' creates ' + name + '.', me, playerName(me, st));
  return out(['You create ' + name + ' (#' + id + ').']);
}
