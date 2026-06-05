// look (FUNCTION, GET) — the GENERIC base, deployed on the `moo` collection
// (`moo:look`) and inherited by EVERY object under moo via the host's ancestor
// walk. Two more-specific definitions OVERRIDE it (showcasing REST/ACT's core
// resolution + the central MOO inheritance idea):
//   * `moo/room:look`        (look-room.js)     — the room prototype, one level down
//   * `moo/thing/1005:look`  (look-notebook.js) — a single object, deepest, wins
// Each carries a `via` field naming the definition that handled the call, so the
// client can show the resolution at work.
//
// Returns the object's OWN presentation: name, description, class, location. It
// deliberately does NOT enumerate the room's contents/exits — a verb has no listing
// capability — that is the client's job via `GET /v1?filter=location=<this>`
// (ADR-0029). Pure/read-only, hence a function (cacheable).
function invoke(input) {
  return {
    via: 'moo:look',
    name: gp('name') || '(nameless)',
    description: gp('description') || 'You see nothing special.',
    class: gp('class') || 'object',
    location: gp('location') || null,
    // A reactive-profile property an owner's onLook hook may set (ADR-0030): your
    // code runs when someone looks at your object, and can leave a greeting here.
    greeting: gp('greeting') || null,
    viewer: sub(),
  };
}
