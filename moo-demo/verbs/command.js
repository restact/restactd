// world:command (action) — the parser/dispatcher. Identifies the actor from the
// bearer subject, parses one LambdaMOO-style command line, resolves dobj/iobj in
// the actor's context, and COMPOSES to world:<cmd> by EXACT name (the compose
// allowlist is a fixed set — see calls= at deploy). Bare directions become `go`.
// Declares calls=world:look,world:say,world:go,world:get,world:drop,world:dig,
//   world:create,world:describe,world:who,world:page,world:emote,world:inventory,world:examine
function invoke(input) {
  var me = actorId();
  if (!me) return notJoined();
  var line = String(input == null ? '' : input).trim();
  if (!line) return out(['Huh?']);
  // refresh presence
  var sub = subject(), players = _json('players', {});
  if (sub && players[sub]) { players[sub].seen = bumpSeq(); savePlayers(players); }

  var p = parseLine(line);
  var cmd = VERBS[p.verb];
  if (!cmd) {
    if (DIRS[p.verb]) { cmd = 'go'; p.dobjStr = p.verb; }
    else return out(["I don't understand \"" + p.verb + "\"."]);
  }
  var st = S();
  var frameObj = {
    text: line, verb: cmd, rest: p.rest,
    dobjStr: p.dobjStr, dobj: resolveRef(p.dobjStr, me, st),
    prep: p.prep, iobjStr: p.iobjStr, iobj: resolveRef(p.iobjStr, me, st)
  };
  return compose('world:' + cmd, JSON.stringify(frameObj));
}
