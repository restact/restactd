// world:look (function) — read-only. With no argument, render the actor's room;
// with a target, render that object's name + description.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var st = S();
  var targetStr = f.dobjStr || f.rest || '';
  if (!targetStr || targetStr === 'here') return out(renderRoom(roomOf(me, st), me, st));
  var id = (f.dobj != null) ? f.dobj : resolveRef(targetStr, me, st);
  if (!id) return out(["You don't see that here."]);
  var o = st.objects[id];
  var lines = ['[1m' + o.name + '[0m'];
  if (o.description) lines.push(o.description);
  if (o.class === 'container' || o.class === 'player') {
    var inside = contentsOf(id, st).map(function (c) { return st.objects[c] ? st.objects[c].name : c; });
    if (inside.length) lines.push((o.class === 'player' ? 'Carrying: ' : 'Contains: ') + inside.join(', ') + '.');
  }
  return out(lines);
}
