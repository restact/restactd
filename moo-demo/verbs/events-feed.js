// events:feed (FUNCTION, GET) — bound to the fixed `events` object. Returns the
// events for one room newer than a sequence number, for the client's ~1Hz poll:
//   GET /v1/events:feed?input=<roomPath>:<sinceSeq>     e.g. moo/1001:7
// Pure read of the events object's own `log:<room>` property, hence a function.
function invoke(input) {
  var s = String(input || '').trim();
  var room = s, since = 0;
  var i = s.lastIndexOf(':');                       // room paths use '/', so the last ':' is the cursor
  if (i >= 0) { room = s.slice(0, i); since = parseInt(s.slice(i + 1), 10) || 0; }
  var cur;
  try { cur = JSON.parse(gp('log:' + room) || '{"n":0,"events":[]}'); } catch (e) { cur = { n: 0, events: [] }; }
  var ev = (cur.events || []).filter(function (e) { return e.seq > since; });
  return { room: room, n: cur.n || 0, events: ev };
}
