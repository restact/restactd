// world:describe (action) — set an object's description.
// "describe here as A cozy den." / "describe me as A tall stranger." / "describe <thing> as ..."
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var f = frame(input);
  // The frame's prep should be `as`; dobjStr is the target, iobjStr the text.
  var targetStr = (f.dobjStr || '').toString().trim();
  var text = (f.iobjStr != null ? f.iobjStr : '').toString().trim();
  if (!targetStr || f.prep !== 'as' || !text)
    return out(['Usage: describe <target> as <text>   (target can be me, here, or a thing)']);
  var st = S();
  var id = (f.dobj != null) ? f.dobj : resolveRef(targetStr, me, st);
  if (!id || !st.objects[id]) return out(["You don't see that here."]);
  st.objects[id].description = text;
  saveObjects(st.objects);
  return out(['Description of ' + st.objects[id].name + ' set.']);
}
