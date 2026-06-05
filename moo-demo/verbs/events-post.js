// events:post (ACTION, POST) — bound to the fixed `events` object. THE shared
// effect of the whole game: it PUBLISHES an event (ADR-0030) that every client
// tails over SSE — no polling, no shared log object. Reached as a direct POST for
// say/emote/page and as an exact-name compose target (`compose('events:post', …)`)
// for take/drop's system narration. The room for chat is derived from the CALLER's
// own player location (so a player cannot inject chat into a room they are not in);
// a `page` is private and is published to the recipient's OWN player topic, which
// only they subscribe to. `publish` is the gated event capability (granted because
// the runner imports it; withhold with `?event=deny`).
function invoke(input) {
  var f = asObj(input);
  var by = sub() || 'someone';
  var kind = f.kind || 'say';
  var room = f.room;
  // Player-originated chat ignores any client-supplied room and uses the caller's
  // actual current room (anti-spoof). System/compose callers may pass room.
  if (kind === 'say' || kind === 'emote' || !room) {
    room = at(ppath(by), 'location') || room;
  }
  var name = at(ppath(by), 'name') || by;
  var ev = { by: by, name: name, kind: kind, text: String(f.text == null ? '' : f.text) };
  if (kind === 'page' && f.to) {
    ev.to = f.to;
    publish('moo/u/' + f.to, 'page', JSON.stringify(ev));   // private → recipient's topic
  } else if (room) {
    publish(room, kind, JSON.stringify(ev));                // room topic → everyone there
  } else {
    return { ok: false, error: 'no-room', lines: ['You are nowhere.'] };
  }
  return { ok: true, room: room };
}
