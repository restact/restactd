// look-notebook (FUNCTION, GET) — deployed on ONE specific object, the dog-eared
// notebook (`moo/thing/1005:look`, three segments / a literal instance path). It
// OVERRIDES both the thing-inherited generic `moo:look` AND any prototype look,
// because it is the deepest, most-specific definition the ancestor walk finds for
// `moo/thing/1005`. This is per-INSTANCE override: a single object carrying its own
// behavior, the finest grain of MOO inheritance — and it is robust precisely
// because it lives one segment deeper than the `moo` / `moo/thing` prototypes.
function invoke(input) {
  return {
    via: 'moo/thing/1005:look',
    name: gp('name') || 'a dog-eared notebook',
    description:
      (gp('description') || 'A small, well-worn notebook.') +
      ' Its pages shimmer faintly — try `@program` to author a verb on it.',
    class: 'thing',
    hint: 'This view is rendered by a look verb deployed on THIS object alone.',
    greeting: gp('greeting') || null,
    viewer: sub(),
  };
}
