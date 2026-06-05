// _lib.js — shared helpers prepended to every `world` verb at deploy time
// (seed.sh deploys each verb as `cat _lib.js verbs/<name>.js`). Every verb is a
// JavaScript verb bound to the single central `world` object, so `obj.get/set`
// read and write world's data-plane properties (ADR-0023). State lives as a few
// string->string props on `world`:
//   objects : id -> {name,description,parent,owner,class,aliases[],source,dest}
//   loc     : id -> containerId            (location graph; contents = inverse)
//   players : subject -> {id,name,seen}    (subject = caller.subject(); seen = gseq)
//   log:<roomId> : {n, events:[{i,type,text,actor,name}]}   (per-room ring buffer)
//   next, gseq   : integer counters (object ids / global event sequence)
// Concurrency is last-writer-wins per key; per-room logs keep the high-frequency
// chatter from clobbering each other (only `loc`/`objects` can race, rarely).

function _json(key, dflt) { var s = obj.get(key); if (!s) return dflt; try { return JSON.parse(s); } catch (e) { return dflt; } }
function S() { return { objects: _json('objects', {}), loc: _json('loc', {}), players: _json('players', {}) }; }
function saveObjects(o) { obj.set('objects', JSON.stringify(o)); }
function saveLoc(l) { obj.set('loc', JSON.stringify(l)); }
function savePlayers(p) { obj.set('players', JSON.stringify(p)); }
function nextId() { var n = parseInt(obj.get('next') || '1', 10); obj.set('next', String(n + 1)); return String(n); }
function bumpSeq() { var n = parseInt(obj.get('gseq') || '0', 10) + 1; obj.set('gseq', String(n)); return n; }
function curSeq() { return parseInt(obj.get('gseq') || '0', 10); }

function subject() { try { return caller.subject(); } catch (e) { return null; } }

// The acting player's record/id, derived from the bearer subject (threads through
// compose unchanged, so every subverb can call this independently).
function actorRec() { var s = subject(); if (!s) return null; var p = _json('players', {}); return p[s] ? Object.assign({ sub: s }, p[s]) : null; }
function actorId() { var r = actorRec(); return r ? String(r.id) : null; }

function notJoined() { return JSON.stringify({ error: 'not-joined', lines: ['You are not connected. Join the world first (the client does this on login).'] }); }

function playerName(id, st) { var o = st.objects[id]; return o ? o.name : ('#' + id); }
function roomOf(id, st) { return st.loc[id]; }
function contentsOf(room, st) { var out = []; for (var k in st.loc) if (st.loc[k] === String(room)) out.push(k); return out; }

// Does object `o` (id) answer to string `s`? matches name substring, exact alias, or #id.
function matchObj(id, o, s) {
  if (!o) return false;
  s = String(s).toLowerCase();
  if (('#' + id) === s) return true;
  if (o.name && o.name.toLowerCase().indexOf(s) >= 0) return true;
  if (o.aliases) for (var i = 0; i < o.aliases.length; i++) if (String(o.aliases[i]).toLowerCase() === s) return true;
  return false;
}

// Resolve a noun string to an object id, in the actor's context.
// Special: me/myself/here. Search order: inventory, room contents, then players.
function resolveRef(str, me, st) {
  if (!str) return null;
  var s = String(str).trim().toLowerCase();
  if (!s) return null;
  if (s === 'me' || s === 'myself') return me;
  if (s === 'here') return roomOf(me, st);
  var room = roomOf(me, st);
  var scope = contentsOf(me, st).concat(contentsOf(room, st));
  for (var i = 0; i < scope.length; i++) if (matchObj(scope[i], st.objects[scope[i]], s)) return scope[i];
  // players anywhere (for page/examine by name)
  for (var k in st.players) { var pid = String(st.players[k].id); if (matchObj(pid, st.objects[pid], s)) return pid; }
  return null;
}

var PREPS = ['with', 'using', 'at', 'to', 'in front of', 'in', 'inside', 'into',
  'on top of', 'on', 'onto', 'from', 'out of', 'over', 'through', 'under',
  'underneath', 'beneath', 'behind', 'beside', 'for', 'about', 'as', 'off'];

var DIRS = { n: 'north', s: 'south', e: 'east', w: 'west', ne: 'northeast', nw: 'northwest',
  se: 'southeast', sw: 'southwest', u: 'up', d: 'down', north: 'north', south: 'south',
  east: 'east', west: 'west', up: 'up', down: 'down', 'in': 'in', out: 'out' };

var VERBS = { look: 'look', l: 'look', say: 'say', "'": 'say', '"': 'say', emote: 'emote',
  ':': 'emote', go: 'go', move: 'go', walk: 'go', get: 'get', take: 'get', drop: 'drop',
  i: 'inventory', inv: 'inventory', inventory: 'inventory', x: 'examine', exam: 'examine',
  examine: 'examine', create: 'create', '@create': 'create', dig: 'dig', '@dig': 'dig',
  describe: 'describe', '@describe': 'describe', '@desc': 'describe', who: 'who',
  page: 'page', '@page': 'page' };

// Split a command line into {verb, rest, dobjStr, prep, iobjStr}. Handles the
// say/emote shorthands ' and " and : with no following space.
function parseLine(line) {
  line = String(line || '').trim();
  var lead = line.charAt(0);
  if (lead === "'" || lead === '"' || lead === ':') { line = lead + ' ' + line.slice(1).trim(); }
  var parts = line.split(/\s+/);
  var verb = (parts.shift() || '').toLowerCase();
  var rest = parts.join(' ');
  // find a preposition token (longest-match for multiword preps)
  var prep = null, dobjStr = rest, iobjStr = '';
  for (var p = 0; p < PREPS.length; p++) {
    var re = new RegExp('(^|\\s)' + PREPS[p].replace(/ /g, '\\s+') + '(\\s|$)', 'i');
    var m = rest.match(re);
    if (m) { prep = PREPS[p]; var idx = m.index + m[1].length; dobjStr = rest.slice(0, idx).trim(); iobjStr = rest.slice(idx + PREPS[p].length).trim(); break; }
  }
  return { verb: verb, rest: rest, dobjStr: dobjStr, prep: prep, iobjStr: iobjStr };
}

// Coerce verb input into a frame object. The parser composes a JSON frame; a
// direct HTTP invocation (POST /v1/world:say "hi") arrives as raw text.
function frame(input) {
  var s = String(input == null ? '' : input);
  var t = s.trim();
  if (t.charAt(0) === '{') { try { var j = JSON.parse(t); if (j && typeof j === 'object') return j; } catch (e) {} }
  return { raw: t, rest: t, text: t, dobjStr: t };
}

// Append an event to a room's log ring buffer + bump the global sequence.
function emit(room, type, text, actorId, actorName) {
  if (room == null) return;
  var key = 'log:' + room;
  var log = _json(key, { n: 0, events: [] });
  log.n = bumpSeq();
  log.events.push({ i: log.n, type: type, text: text, actor: actorId, name: actorName });
  if (log.events.length > 60) log.events = log.events.slice(-60);
  obj.set(key, JSON.stringify(log));
}

// Render a room to an array of display lines, from `me`'s vantage point.
function renderRoom(room, me, st) {
  var o = st.objects[room];
  var lines = [];
  lines.push('[1m' + (o ? o.name : ('#' + room)) + '[0m');
  if (o && o.description) lines.push(o.description);
  var here = contentsOf(room, st);
  var ppl = [], things = [], exits = [];
  for (var i = 0; i < here.length; i++) {
    var id = here[i], x = st.objects[id];
    if (!x || id === me) continue;
    if (x.class === 'exit') exits.push(x.name);
    else if (x.class === 'player') ppl.push(x.name);
    else things.push(x.name);
  }
  if (things.length) lines.push('You see ' + things.join(', ') + ' here.');
  if (ppl.length) lines.push(ppl.join(', ') + (ppl.length > 1 ? ' are' : ' is') + ' here.');
  if (exits.length) lines.push('Exits: ' + exits.join(', ') + '.');
  return lines;
}

// Find an exit object located in `room` answering to direction/name `dir`.
function findExit(room, dir, st) {
  var here = contentsOf(room, st);
  var want = (DIRS[dir] || dir || '').toLowerCase();
  for (var i = 0; i < here.length; i++) {
    var id = here[i], x = st.objects[id];
    if (!x || x.class !== 'exit') continue;
    if (matchObj(id, x, want) || matchObj(id, x, dir)) return id;
  }
  return null;
}

function out(lines, extra) { var o = { lines: lines }; if (extra) for (var k in extra) o[k] = extra[k]; return JSON.stringify(o); }
