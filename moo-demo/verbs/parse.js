// moo:parse (FUNCTION, GET) — bound to the `moo` collection. A PURE function that
// tokenizes one LambdaMOO-style command line into {verb, dobj, prep, iobj}. It does
// NOT dispatch (no side effects, no compose) — this is "parse, don't dispatch": the
// client takes the parse, resolves nouns against the live object graph with
// `GET /v1?filter=…`, and issues the real REST/ACT call (a PUT to a noun, a POST to
// an action, a GET to a function). Keeping the grammar server-side as a function
// means the command pipeline itself exercises a GET-invoked verb.
function invoke(input) {
  var line = String(input || '').trim();
  // say/emote/page shorthands: ' " :
  var lead = line.charAt(0);
  if (lead === "'" || lead === '"') return { verb: 'say', dobj: line.slice(1).trim(), prep: null, iobj: '' };
  if (lead === ':') return { verb: 'emote', dobj: line.slice(1).trim(), prep: null, iobj: '' };
  var parts = line.split(/\s+/);
  var verb = (parts.shift() || '').toLowerCase();
  var preps = { 'in': 1, 'on': 1, 'at': 1, 'to': 1, 'with': 1, 'from': 1, 'into': 1, 'onto': 1, 'as': 1 };
  var dobj = [], iobj = [], prep = null, cur = dobj;
  for (var i = 0; i < parts.length; i++) {
    var w = parts[i];
    if (!prep && preps[w.toLowerCase()]) { prep = w.toLowerCase(); cur = iobj; }
    else cur.push(w);
  }
  return { verb: verb, dobj: dobj.join(' '), prep: prep, iobj: iobj.join(' '), rest: dobj.concat(iobj).join(' ') };
}
