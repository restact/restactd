// events:post (ACTION, POST) — bound to the fixed `events` object. THE shared
// effect of the whole game: it appends to a per-room log ring buffer (`log:<room>`
// keyed per room so concurrent chatter in different rooms never clobbers — writes
// are last-writer-wins PER KEY). This is a self-write on the `events` object, so it
// is a legal exact-name compose target (`compose('events:post', …)`) for go/take/
// drop and a direct POST for say/emote/page. The room for chat is derived from the
// CALLER's own player location (so a player cannot inject chat into a room they are
// not in); system events (arrivals/departures) pass the room explicitly.
function invoke(input) {
  var f = asObj(input);
  var by = sub() || 'someone';
  var kind = f.kind || 'say';
  var room = f.room;
  // For player-originated chat, ignore any client-supplied room and use the
  // caller's actual current room (anti-spoof). System/compose callers pass room.
  if (kind === 'say' || kind === 'emote' || !room) {
    room = at(ppath(by), 'location') || room;
  }
  if (!room) return { ok: false, error: 'no-room', lines: ['You are nowhere.'] };
  var key = 'log:' + room;
  var cur;
  try { cur = JSON.parse(gp(key) || '{"n":0,"events":[]}'); } catch (e) { cur = { n: 0, events: [] }; }
  cur.n = (cur.n || 0) + 1;
  var name = at(ppath(by), 'name') || by;
  var ev = { seq: cur.n, by: by, name: name, kind: kind, text: String(f.text == null ? '' : f.text) };
  if (f.to) ev.to = f.to;                          // page: addressee subject
  cur.events.push(ev);
  if (cur.events.length > 100) cur.events = cur.events.slice(-100);
  sp(key, JSON.stringify(cur));
  return { ok: true, seq: cur.n, room: room };
}
