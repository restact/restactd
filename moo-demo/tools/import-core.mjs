#!/usr/bin/env node
// import-core.mjs — parse a LambdaMOO "Format Version 4" database and emit a
// seed/world.json shaped for the REST/ACT central `world` object (ADR-0023 data
// plane). We import the CORE CLASS HIERARCHY + The First Room + the wizard
// player from LambdaCore, then SYNTHESIZE a small explorable starter area
// (LambdaCore is a bare core: it ships almost no rooms). Everything is logged
// imported-vs-synthesized; nothing is silently invented.
//
// Output shape (all values become string→string props on the `world` object):
//   objects : JSON map id -> {name,description,parent,owner,class,aliases,source,dest}
//   loc     : JSON map id -> containerId       (location graph; contents = inverse)
//   players : JSON map subject -> playerId     (seeded empty; seed.sh wires demo users)
//   next    : next free integer object id
//
// Usage: node moo-demo/tools/import-core.mjs [path/to/LambdaCore.db]
import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, '..');
const DB = process.argv[2] || resolve(ROOT, 'core/LambdaCore.db');
const OUT = resolve(ROOT, 'seed/world.json');

// ---- LambdaMOO var type codes (DB v4) ----
const T_INT = 0, T_OBJ = 1, T_STR = 2, T_ERR = 3, T_LIST = 4,
      T_CLEAR = 5, T_NONE = 6, T_FLOAT = 9;

function parse(text) {
  const L = text.split('\n');
  let i = 0;
  const next = () => L[i++];
  const nextInt = () => parseInt(next(), 10);

  const magic = next();
  if (!/LambdaMOO Database, Format Version 4/.test(magic))
    throw new Error(`unexpected header: ${magic}`);
  const nobjs = nextInt();
  const nprogs = nextInt();
  nextInt();                       // dummy
  const nusers = nextInt();
  const players = [];
  for (let u = 0; u < nusers; u++) players.push(nextInt());

  function parseValue() {
    const t = nextInt();
    switch (t) {
      case T_INT:   return { t: 'int', v: nextInt() };
      case T_OBJ:   return { t: 'obj', v: nextInt() };
      case T_STR:   return { t: 'str', v: next() };
      case T_ERR:   return { t: 'err', v: nextInt() };
      case T_FLOAT: return { t: 'float', v: parseFloat(next()) };
      case T_CLEAR: return { t: 'clear' };
      case T_NONE:  return { t: 'none' };
      case T_LIST: {
        const n = nextInt(); const items = [];
        for (let k = 0; k < n; k++) items.push(parseValue());
        return { t: 'list', v: items };
      }
      default: throw new Error(`unknown value type ${t} at line ${i}`);
    }
  }

  const objs = new Map();
  while (i < L.length && /^#-?\d+/.test(L[i]) && !/:/.test(L[i])) {
    const m = L[i++].match(/^#(-?\d+)(\s+recycled)?\s*$/);
    const id = parseInt(m[1], 10);
    if (m[2]) { objs.set(id, { id, recycled: true }); continue; }
    const name = next();
    next();                        // deprecated old-handle line (blank)
    const flags = nextInt();
    const owner = nextInt();
    const location = nextInt();
    nextInt();                     // contents (first child obj) — derivable, skip
    nextInt();                     // next (sibling in location)
    const parent = nextInt();
    nextInt();                     // child (first)
    nextInt();                     // sibling
    const nverbs = nextInt();
    for (let v = 0; v < nverbs; v++) { next(); next(); next(); next(); } // name,owner,perms,prep
    const npropdefs = nextInt();
    const propdefs = [];
    for (let p = 0; p < npropdefs; p++) propdefs.push(next());
    const npropvals = nextInt();
    const propvals = [];
    for (let p = 0; p < npropvals; p++) {
      const value = parseValue();
      nextInt();                   // prop owner
      nextInt();                   // prop perms
      propvals.push(value);
    }
    objs.set(id, { id, name, flags, owner, location, parent, propdefs, propvals });
  }
  return { nobjs, nprogs, players, objs };
}

// Full ordered property-name list for an object, matching the on-disk propval
// order: the object's OWN new propdefs FIRST, then its parent's, on up to root.
// (Verified against #0: propval[0] is #0's own first propdef `builder` = #4, and
// npropvals = own propdefs + inherited, so self-first is the correct order.)
function fullPropNames(objs, id) {
  const names = [];
  for (let o = id; o !== -1 && objs.has(o) && !objs.get(o).recycled; o = objs.get(o).parent)
    names.push(...(objs.get(o).propdefs || []));
  return names;
}

// Resolve a named property's value on an object, following TYPE_CLEAR up the
// parent chain (clear = "inherit"). Returns a parsed value node or undefined.
function resolveProp(objs, id, want) {
  for (let o = id; o !== -1 && objs.has(o) && !objs.get(o).recycled; o = objs.get(o).parent) {
    const ob = objs.get(o);
    const names = fullPropNames(objs, o);
    const idx = names.indexOf(want);
    if (idx < 0) continue;
    const val = ob.propvals[idx];
    if (!val || val.t === 'clear') continue;   // inherit from parent
    return val;
  }
  return undefined;
}

// Flatten a value node to a plain JS scalar/array for JSON embedding.
function plain(val) {
  if (!val) return undefined;
  switch (val.t) {
    case 'str': return val.v;
    case 'int': case 'float': return val.v;
    case 'obj': return `#${val.v}`;
    case 'list': return val.v.map(plain);
    default: return undefined;
  }
}

const FLAG_PLAYER = 0x01;  // LambdaMOO object flag bits

function main() {
  const text = readFileSync(DB, 'utf8');
  const { nobjs, players, objs } = parse(text);
  const valid = [...objs.values()].filter(o => !o.recycled);
  console.error(`parsed: ${objs.size} object slots (${valid.length} live, ${objs.size - valid.length} recycled), header nobjs=${nobjs}, ${players.length} players`);

  // #0 system object carries the $-name -> objid map as TYPE_OBJ properties.
  const sys = objs.get(0);
  const sysNames = fullPropNames(objs, 0);
  const corified = {};                       // $name -> objid
  sysNames.forEach((nm, idx) => {
    const v = sys.propvals[idx];
    if (v && v.t === 'obj' && v.v >= 0) corified[nm] = v.v;
  });
  const classWanted = ['root_class', 'room', 'exit', 'thing', 'container', 'note',
                       'player', 'prog', 'wizard', 'generic_editor', 'string_utils'];
  const classIds = {};
  for (const c of classWanted) if (c in corified) classIds[c] = corified[c];
  const firstRoom = corified['player_start'] ?? corified['first_room'];
  console.error(`corified classes found: ${Object.keys(classIds).map(k => `$${k}=#${classIds[k]}`).join(', ')}`);
  console.error(`player_start (first room) = ${firstRoom != null ? '#' + firstRoom : '(none)'}`);

  // Map any objid to a human class label by walking parents to a corified class.
  // Only the real generic classes label objects — pointer-style corified names
  // (player_start, first_room, *_utils) are not classes.
  const CLASS_NAMES = new Set(['root_class', 'room', 'exit', 'thing', 'container',
    'note', 'player', 'prog', 'programmer', 'builder', 'wiz', 'wizard',
    'generic_editor', 'hacker', 'housekeeper']);
  const idToClass = {};
  for (const [nm, oid] of Object.entries(corified)) if (CLASS_NAMES.has(nm)) idToClass[oid] = nm;
  function classOf(id) {
    for (let o = id; o !== -1 && objs.has(o); o = objs.get(o).parent)
      if (idToClass[o]) return idToClass[o];
    return 'object';
  }

  // ---- Selection: core classes + first room + player objects ----
  const selected = new Set();
  for (const oid of Object.values(classIds)) selected.add(oid);
  if (firstRoom != null) selected.add(firstRoom);
  const playerObjs = valid.filter(o => (o.flags & FLAG_PLAYER) && o.id >= 0);
  for (const p of playerObjs) selected.add(p.id);
  // include contents of the first room (things sitting there)
  if (firstRoom != null)
    for (const o of valid) if (o.location === firstRoom) selected.add(o.id);

  const objectsOut = {};
  const locOut = {};
  let maxId = 0;
  const labelOf = (id) => {
    const o = objs.get(id);
    return o && !o.recycled ? (o.name || `#${id}`) : `#${id}`;
  };
  for (const id of [...selected].sort((a, b) => a - b)) {
    const o = objs.get(id);
    if (!o || o.recycled) continue;
    maxId = Math.max(maxId, id);
    const desc = plain(resolveProp(objs, id, 'description'));
    const aliases = plain(resolveProp(objs, id, 'aliases'));
    const entry = {
      name: o.name || `#${id}`,
      description: Array.isArray(desc) ? desc.join('\n') : (desc || ''),
      parent: o.parent >= 0 ? labelOf(o.parent) : '',
      owner: o.owner >= 0 ? labelOf(o.owner) : '',
      class: classOf(id),
      aliases: Array.isArray(aliases) ? aliases : (aliases ? [aliases] : []),
    };
    objectsOut[id] = entry;
    if (o.location >= 0) locOut[id] = String(o.location);
  }
  const importedCount = Object.keys(objectsOut).length;
  console.error(`imported ${importedCount} core objects (classes + first room + ${playerObjs.length} players + first-room contents)`);

  // ---- Synthesize a tiny explorable starter area (LambdaCore has ~no rooms) ----
  // Ids continue after the imported max. Rooms, two exits, and a couple of things,
  // all parented onto the imported core classes so the hand-ported verbs see a
  // consistent graph. Clearly logged as SYNTHESIZED, not imported.
  const roomClass = labelOf(classIds.room ?? -1);
  const exitClass = labelOf(classIds.exit ?? -1);
  const thingClass = labelOf(classIds.thing ?? -1);
  const startId = firstRoom != null ? String(firstRoom) : null;
  let nid = Math.max(maxId, 1000) + 1;       // keep synthesized ids clearly above core
  const synth = (id, e) => { objectsOut[id] = e; };
  const ids = {};
  const fresh = (k) => (ids[k] = nid++);

  const living = fresh('living');
  const garden = fresh('garden');
  synth(living, { name: 'The Living Room',
    description: 'A comfortable room with a worn but cozy sofa, a crackling fireplace, and shelves of well-thumbed books. An archway opens onto a garden to the north.',
    parent: roomClass, owner: 'Wizard', class: 'room', aliases: ['lr', 'living room'] });
  synth(garden, { name: 'The Garden',
    description: 'A small walled garden. Ivy climbs the brick, a stone bench sits by a bubbling fountain, and the smell of jasmine hangs in the air. The archway back to the living room lies south.',
    parent: roomClass, owner: 'Wizard', class: 'room', aliases: ['garden'] });

  const n_exit = fresh('n_exit');
  const s_exit = fresh('s_exit');
  synth(n_exit, { name: 'north', description: 'an archway leading north', parent: exitClass,
    owner: 'Wizard', class: 'exit', aliases: ['n', 'north'], source: String(living), dest: String(garden) });
  synth(s_exit, { name: 'south', description: 'an archway leading south', parent: exitClass,
    owner: 'Wizard', class: 'exit', aliases: ['s', 'south'], source: String(garden), dest: String(living) });
  locOut[n_exit] = String(living);
  locOut[s_exit] = String(garden);

  const book = fresh('book');
  const rose = fresh('rose');
  synth(book, { name: 'a dog-eared notebook',
    description: 'A small notebook. Its pages invite you to write — try authoring a verb on it.',
    parent: thingClass, owner: 'Wizard', class: 'thing', aliases: ['notebook', 'book'] });
  synth(rose, { name: 'a red rose',
    description: 'A single red rose, dew still on its petals.',
    parent: thingClass, owner: 'Wizard', class: 'thing', aliases: ['rose', 'flower'] });
  locOut[book] = String(living);
  locOut[rose] = String(garden);

  const synthIds = [living, garden, n_exit, s_exit, book, rose];
  console.error(`synthesized ${synthIds.length} starter-area objects: Living Room #${living}, Garden #${garden}, 2 exits, 2 things`);

  // Where do new players spawn? Prefer the synthesized Living Room (it has exits to walk).
  const spawn = String(living);

  const world = {
    objects: JSON.stringify(objectsOut),
    loc: JSON.stringify(locOut),
    players: JSON.stringify({}),             // seed.sh maps demo subjects -> player ids
    next: String(nid),
    spawn,                                   // default room id for newly-arriving players
    firstRoom: startId ?? spawn,
  };

  mkdirSync(dirname(OUT), { recursive: true });
  writeFileSync(OUT, JSON.stringify(world, null, 2));
  const totalObjs = Object.keys(objectsOut).length;
  console.error(`wrote ${OUT}`);
  console.error(`  world.objects: ${totalObjs} objects (${importedCount} imported + ${synthIds.length} synthesized)`);
  console.error(`  world.loc:     ${Object.keys(locOut).length} placements`);
  console.error(`  world.next:    ${nid}, spawn room: #${spawn}`);
}

main();
