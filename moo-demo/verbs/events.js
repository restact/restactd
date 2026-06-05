// world:events (function) — read-only poll endpoint for the SPA. Input is
// "<roomId>:<sinceSeq>" (or JSON {room, since}); returns the room-log events with
// i > sinceSeq plus the current high-water mark `n`. Page events are included;
// the client filters those to the ones addressed to it.
function invoke(input) {
  var f = frame(input);
  var room, since = 0;
  if (f.room != null) { room = String(f.room); since = parseInt(f.since || 0, 10); }
  else {
    var s = (f.raw || f.rest || '').toString();
    var c = s.lastIndexOf(':');
    if (c >= 0) { room = s.slice(0, c); since = parseInt(s.slice(c + 1), 10) || 0; }
    else room = s;
  }
  var log = _json('log:' + room, { n: 0, events: [] });
  var newer = log.events.filter(function (e) { return e.i > since; });
  return JSON.stringify({ n: log.n, room: room, events: newer });
}
