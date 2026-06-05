#!/usr/bin/env node
// to-objects.mjs — transform the imported central-`world` blob (seed/world.json,
// produced by import-core.mjs from the LambdaMOO DB) into the IDIOMATIC REST/ACT
// shape: one real object per MOO object, each carrying its own data-plane
// properties (ADR-0023) instead of being a key inside one giant JSON blob.
//
// Objects live under a PROTOTYPE subtree keyed by their MOO class, so the host's
// ancestor-walk verb resolution does real work (this is REST/ACT's distinctive
// core feature, and the central MOO idea — `$room`/`$thing`/`$player` prototypes
// with per-instance override):
//
//   rooms  -> moo/room/<id>     things -> moo/thing/<id>
//   exits  -> moo/exit/<id>     players-> moo/u/<id>   (live players: moo/u/<subject>)
//
// A base verb is deployed on the prototype COLLECTION (e.g. `moo/thing:look`, two
// segments) and inherited by every instance (`moo/thing/5`, three segments) via the
// ancestor walk; a more-specific verb on a literal instance path overrides it. (The
// override MUST differ in DEPTH — within one depth, literal-vs-wildcard is not
// disambiguated — so base verbs go on collections, overrides on instance paths.)
//
// Emits seed/objects.json:
//   { "objects": [ { "path": "moo/room/1001", "props": { name, … } }, … ],
//     "meta":     { "spawn": "moo/room/1001", "firstRoom": "moo/room/62" },
//     "registry": { "next": "1008" } }
//
// `location`/`source`/`dest` are rewritten from bare numeric ids to full prototype
// paths (using each TARGET's class) so a verb can `obj.get-at(path, …)` them
// directly. All values are strings (the data plane is string→string); arrays are
// JSON-encoded.
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..');
const world = JSON.parse(readFileSync(join(root, 'seed', 'world.json'), 'utf8'));
const objects = JSON.parse(world.objects || '{}');
const loc = JSON.parse(world.loc || '{}');

// Map a MOO class to its prototype segment. Unknown classes default to `thing`.
function kindOf(cls) {
  switch (String(cls || '')) {
    case 'room':
    case 'generic_editor':
      return 'room';
    case 'exit':
      return 'exit';
    case 'player':
      return 'u';
    default:
      return 'thing';
  }
}

// First pass: id -> full prototype path, keyed by the object's OWN class.
const idToPath = {};
for (const [id, o] of Object.entries(objects)) idToPath[id] = `moo/${kindOf(o.class)}/${id}`;

// Resolve a reference (a bare id) to the target's prototype path. Unknown ids fall
// back to the legacy `moo/<id>` (they were dangling in the core import anyway).
const ref = (id) =>
  id === undefined || id === null || id === '' ? undefined : idToPath[id] || `moo/${id}`;

const records = [];
for (const [id, o] of Object.entries(objects)) {
  const props = {};
  if (o.name) props.name = String(o.name);
  if (o.description) props.description = String(o.description);
  if (o.class) props.class = String(o.class);
  if (o.parent) props.parent = String(o.parent); // a class name (informational)
  if (Array.isArray(o.aliases) && o.aliases.length) props.aliases = JSON.stringify(o.aliases);
  const where = ref(loc[id]);
  if (where) props.location = where;
  const src = ref(o.source);
  if (src) props.source = src;
  const dst = ref(o.dest);
  if (dst) props.dest = dst;
  records.push({ path: idToPath[id], props });
}

// A pokeable creature in the starter room: a per-object CUSTOM verb (`:poke`) and a
// per-instance look OVERRIDE are deployed on it (seed.sh), so it showcases both
// inheritance and bespoke per-object verbs. (Classic LambdaMOO cockatoo.)
const COCKATOO = '1007';
records.push({
  path: `moo/thing/${COCKATOO}`,
  props: {
    name: 'a scarlet cockatoo',
    description: 'A scarlet cockatoo preens on a brass perch, eyeing you sidelong.',
    class: 'creature',
    parent: 'generic thing',
    aliases: JSON.stringify(['cockatoo', 'bird']),
    location: ref(world.spawn) || ref(world.firstRoom) || 'moo/room/62',
  },
});

// Deterministic order: explorable starter area (>=1000) last so it reads nicely.
records.sort((a, b) => {
  const na = Number(a.path.split('/').pop());
  const nb = Number(b.path.split('/').pop());
  return na - nb;
});

const out = {
  objects: records,
  meta: {
    spawn: ref(world.spawn) || ref(world.firstRoom) || 'moo/room/62',
    firstRoom: ref(world.firstRoom) || 'moo/room/62',
  },
  registry: { next: String(Math.max(Number(world.next || '1007'), Number(COCKATOO) + 1)) },
};

writeFileSync(join(root, 'seed', 'objects.json'), JSON.stringify(out, null, 2) + '\n');
console.error(
  `wrote seed/objects.json: ${records.length} objects, spawn=${out.meta.spawn}, next=${out.registry.next}`,
);
