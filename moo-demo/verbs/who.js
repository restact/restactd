// world:who (function) — read-only roster of connected players. "Online" = seen
// within the last 8 global events (a coarse, time-free liveness heuristic).
function invoke(input) {
  var st = S();
  var now = curSeq();
  var rows = [];
  for (var sub in st.players) {
    var rec = st.players[sub];
    var id = String(rec.id);
    var o = st.objects[id];
    var room = roomOf(id, st);
    var rname = (room && st.objects[room]) ? st.objects[room].name : '(void)';
    var live = (now - (rec.seen || 0)) <= 8;
    rows.push({ name: o ? o.name : rec.name, id: id, room: rname, online: live });
  }
  rows.sort(function (a, b) { return (b.online - a.online) || a.name.localeCompare(b.name); });
  var lines = ['Connected players:'];
  for (var i = 0; i < rows.length; i++)
    lines.push('  ' + (rows[i].online ? '*' : ' ') + ' ' + rows[i].name + '  — ' + rows[i].room);
  if (rows.length === 0) lines.push('  (nobody)');
  return out(lines, { who: rows });
}
