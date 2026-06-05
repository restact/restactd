// poke (ACTION, POST) — a BESPOKE verb on ONE object: the scarlet cockatoo
// (moo/thing/1007:poke). Unlike the prototype verbs (take/drop/look on a whole
// subtree), this verb is deployed on a single concrete object, so the host
// resolves it for that object alone. It is the classic LambdaMOO "poke the
// cockatoo": the client discovers the verb from the object's advertised verbs
// ($verbs / discovery) and dispatches it at runtime — objects carrying their own
// behavior, found dynamically, capability-confined like any other verb. It
// narrates to the room by composing the shared events:post (event.publish → SSE).
function invoke(input) {
  var me = sub();
  var nm = gp('name') || 'the creature';
  var here = gp('location');
  var retorts = [
    'squawks indignantly',
    'ruffles its feathers and glares',
    'screeches and snaps at your finger',
    'bobs its head and whistles a rude little tune',
  ];
  // Deterministic pick (no host RNG needed): vary by caller + name length.
  var pick = retorts[(String(me || 'x').length + nm.length) % retorts.length];
  if (here) post(here, 'emote', nm + ' ' + pick + '.');
  return { ok: true, lines: ['You poke ' + nm + '. It ' + pick + '.'] };
}
