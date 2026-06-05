#!/usr/bin/env node
// to-objects.mjs — transform the imported central-`world` blob (seed/world.json,
// produced by import-core.mjs from the LambdaMOO DB) into the IDIOMATIC REST/ACT
// shape: one real object per MOO object, addressed at `moo/<id>`, each carrying
// its own data-plane properties (ADR-0023) instead of being a key inside one
// giant JSON blob. Emits seed/objects.json:
//
//   { "objects": [ { "path": "moo/1001", "props": { name, description, … } }, … ],
//     "meta":     { "spawn": "moo/1001", "firstRoom": "moo/62" },
//     "registry": { "next": "1007" } }
//
// `location`/`source`/`dest` are rewritten from bare numeric ids to full object
// paths (`moo/<id>`) so a verb can `obj.get-at(path, …)` them directly. All values
// are strings (the data plane is string→string); arrays are JSON-encoded.
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..');
const world = JSON.parse(readFileSync(join(root, 'seed', 'world.json'), 'utf8'));
const objects = JSON.parse(world.objects || '{}');
const loc = JSON.parse(world.loc || '{}');

const ref = (id) => (id === undefined || id === null || id === '' ? undefined : `moo/${id}`);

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
  records.push({ path: `moo/${id}`, props });
}
// Deterministic order: explorable starter area (>=1000) last so it reads nicely.
records.sort((a, b) => {
  const na = Number(a.path.split('/')[1]);
  const nb = Number(b.path.split('/')[1]);
  return na - nb;
});

const out = {
  objects: records,
  meta: {
    spawn: ref(world.spawn) || ref(world.firstRoom) || 'moo/62',
    firstRoom: ref(world.firstRoom) || 'moo/62',
  },
  registry: { next: String(world.next || '1007') },
};

writeFileSync(join(root, 'seed', 'objects.json'), JSON.stringify(out, null, 2) + '\n');
console.error(
  `wrote seed/objects.json: ${records.length} objects, spawn=${out.meta.spawn}, next=${out.registry.next}`,
);
