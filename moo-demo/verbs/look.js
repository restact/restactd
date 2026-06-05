// look (FUNCTION, GET) — bound to moo/{id} and moo/u/{id}. Returns the object's
// OWN presentation: name, description, class, location. It deliberately does NOT
// enumerate the room's contents/exits — a verb has no listing capability — that
// is the client's job via `GET /v1?filter=location=<this>` (ADR-0029). So a room
// view is composed client-side: this verb renders the prose, the query lists what
// is inside. Pure/read-only, hence a function (cacheable).
function invoke(input) {
  return {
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
