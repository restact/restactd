// world:inventory (function) — read-only list of what the actor is carrying.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var st = S();
  var mine = contentsOf(me, st).map(function (id) { return st.objects[id] ? st.objects[id].name : ('#' + id); });
  if (!mine.length) return out(['You are empty-handed.']);
  return out(['You are carrying:'].concat(mine.map(function (n) { return '  ' + n; })));
}
