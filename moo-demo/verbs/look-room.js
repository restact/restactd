// look-room (FUNCTION, GET) — deployed on the ROOM prototype (`moo/room:look`,
// two segments). It OVERRIDES the generic `moo:look` for every room, because the
// ancestor walk takes the most-specific (deepest) definition first: looking at
// `moo/room/1001` matches `moo/room:look` (anc length 2) before `moo:look`
// (anc length 1). This is exactly MOO's `$room:look` specializing `$root:look`.
//
// A room presents itself as a PLACE: it adds an `ambience` line and flags itself so
// the client renders contents/exits. (Listing what is inside is still the client's
// job via `GET /v1?filter=location=<this>` — a verb has no enumeration capability.)
function invoke(input) {
  var name = gp('name') || '(an unnamed place)';
  return {
    via: 'moo/room:look',
    name: name,
    description: gp('description') || 'An unremarkable space.',
    class: 'room',
    isPlace: true,
    ambience: 'You are in ' + name + '.',
    greeting: gp('greeting') || null,
    viewer: sub(),
  };
}
