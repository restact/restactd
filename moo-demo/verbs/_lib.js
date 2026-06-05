// _lib.js — helpers prepended to every JavaScript verb at deploy time
// (seed.sh deploys each verb as `cat _lib.js verbs/<name>.js`). Unlike the old
// central-`world` design, every verb here is bound to a REAL per-object noun:
// rooms/things/exits live at `moo/<id>`, players at `moo/u/<subject>`, and a verb
// reads/writes the data of the object it was invoked on via `obj` (ADR-0023).
// A verb only ever mutates its OWN bound object; the one shared effect — the
// per-room event stream — is reached by composing the fixed `events:post`
// (exact-name, the compose allowlist). Identity is the ambient `caller`
// capability (ADR-0027); it threads through compose unchanged.

function sub() { try { return caller.subject(); } catch (e) { return null; } }
function gp(n) { return obj.get(n); }
function sp(n, v) { obj.set(n, v == null ? '' : String(v)); }
// Read another object's property (ACL-gated, read-only) — used to follow exits
// and to find the caller's current room from their player object.
function at(p, n) { try { return obj.getAt(p, n); } catch (e) { return null; } }

function ppath(s) { return 'moo/u/' + s; }                 // a subject -> its player object path
function myRoom(s) { return at(ppath(s || sub()), 'location'); }
function nameOf(path) { return at(path, 'name') || path; }
function jarr(s) { try { return JSON.parse(s || '[]'); } catch (e) { return []; } }

// Append to the shared, per-room event stream by composing the fixed `events:post`
// action (the only cross-object effect; everything else is a self-write).
function post(room, kind, text) {
  try { compose('events:post', JSON.stringify({ room: room, kind: kind, text: text })); } catch (e) { }
}

// Parse a verb's input: a JSON object if it looks like one, else `{raw:<string>}`.
function asObj(input) {
  if (input == null) return {};
  var s = String(input).trim();
  if (!s) return {};
  if (s.charAt(0) === '{') { try { return JSON.parse(s); } catch (e) { } }
  return { raw: s };
}
