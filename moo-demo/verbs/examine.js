// world:examine (function) — read-only detailed view: name, #id, class, owner,
// description, aliases, and (for live-authored objects) a hint about its verbs.
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  var st = S();
  var id = (f.dobj != null) ? f.dobj : resolveRef(f.dobjStr || f.rest || f.raw, me, st);
  if (!id) return out(["You don't see that here."]);
  var o = st.objects[id];
  var lines = ['[1m' + o.name + '[0m (#' + id + ')'];
  lines.push('class: ' + (o.class || 'object') + '   owner: ' + (o.owner || '?'));
  if (o.description) lines.push(o.description);
  if (o.aliases && o.aliases.length) lines.push('aliases: ' + o.aliases.join(', '));
  if (o.source || o.dest) lines.push('exit: ' + o.source + ' -> ' + o.dest);
  return out(lines);
}
