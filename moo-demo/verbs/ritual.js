// ritual (ACTION, POST) — bound to the THING prototype (moo/thing). A deliberately
// drawn-out "ritual" meant to be invoked ASYNCHRONOUSLY: the client sends
// `Prefer: respond-async`, the host replies 202 + `Location: /operations/{id}`,
// runs this verb in the background, and the client polls the operation to
// completion (AIP-151). This is REST/ACT's async-operations feature — the protocol
// analogue of a MOO forked/suspended task — exercised end to end. The verb is
// metered and capability-confined like any other: it publishes a "begins" event,
// does bounded "channeling" work, self-writes a result counter, and publishes
// "completes" over the shared events:post (event.publish → SSE).
function invoke(input) {
  var me = sub();
  var nm = gp('name') || 'the focus';
  var here = gp('location') || myRoom(me);
  if (here) post(here, 'emote', nameOf(ppath(me)) + ' begins a slow ritual over ' + nm + '.');
  // Bounded compute (well within the fuel budget) — stands in for a long task.
  var acc = 0;
  for (var i = 0; i < 200000; i++) acc = (acc + i) % 100003;
  var n = parseInt(gp('brewed') || '0', 10) + 1;
  sp('brewed', String(n)); // self-write: undeclared prop, writable on the verb path
  if (here) post(here, 'system', nm + ' shimmers; the ritual completes (×' + n + ').');
  return {
    ok: true,
    brewed: n,
    check: acc,
    lines: ['The ritual over ' + nm + ' completes. (brewed ×' + n + ')'],
  };
}
