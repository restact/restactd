// LikeC4 resolves inclusion, nesting and relationships, including edges lifted to a
// parent. Use its computed graph so the static pages and the local explorer agree.
// Keep the Pages labels short. Longer module descriptions live in the explorer.
import { mkdirSync, readdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { LikeC4 } from 'likec4';
import { readPalette } from './gen-c4.mjs';

const here = import.meta.dirname;
const palette = readPalette(join(here, '../src/styles/theme.css'));

// Mermaid entity codes keep punctuation in titles out of the flowchart syntax.
function label(text) {
  return text.replace(/\s+/g, ' ').replace(/["<>|#&\x60]/g, c => '#' + c.charCodeAt(0) + ';');
}

function mermaid({ nodes, edges, autoLayout, id, title }) {
  if (!nodes.length) throw new Error(id + ': empty LikeC4 view');
  // HTML labels get clipped when a web font is wider than the build machine's font.
  // Native SVG text also works in standalone viewers that cannot render foreignObject.
  const lines = ['---', 'config:', '  htmlLabels: false', '---', 'flowchart ' + autoLayout.direction];
  if (title) lines.push('  accTitle: ' + label(title));
  const byId = new Map(nodes.map((node, i) => [node.id, { ...node, key: 'n' + i }]));
  function draw(node) {
    const { key, kind, title, technology, tags, children } = node;
    if (children.length) {
      lines.push('  subgraph ' + key + '["' + label(title) + '"]');
      for (const child of children) draw(byId.get(child));
      lines.push('  end');
      return;
    }
    const role = tags.includes('Focus') ? 'focus' : tags.includes('External') ? 'external'
      : kind === 'person' ? 'person' : 'element';
    const detail = technology && kind !== 'component' ? '<br/>' + label(technology) : '';
    lines.push('  ' + key + '["' + label(title) + detail + '"]');
    const ink = role === 'external' ? palette.inkSoft : palette.ink;
    lines.push('  style ' + key + ' fill:' + palette[role] + ',stroke:' + palette[role + 'Line'] +
      ',color:' + ink + ',stroke-width:' + (role === 'focus' ? 3 : 1.5) + 'px');
  }
  for (const node of byId.values()) if (!node.parent) draw(node);
  for (const edge of edges) {
    const from = byId.get(edge.source).key;
    const to = byId.get(edge.target).key;
    // Component arrows all mean "uses". The page gives the key once.
    const text = edge.label && edge.label !== 'uses' ? '|"' + label(edge.label) + '"|' : '';
    lines.push('  ' + from + (edge.dir === 'both' ? ' <-->' : ' -->') + text + ' ' + to);
  }
  return lines.join('\n') + '\n';
}

export async function exportViews(workspace, out) {
  const project = await LikeC4.fromWorkspace(workspace, { throwIfInvalid: true, logger: false });
  try {
    const model = await project.computedModel();
    const files = new Map();
    for (const { $view: view } of model.views()) {
      if (!view.sourcePath) continue; // LikeC4's implicit landscape index
      if (!/^[\w-]+$/.test(view.id)) throw new Error('Unexpected view id: ' + view.id);
      files.set('likec4-' + view.id + '.mmd', mermaid(view));
    }
    if (!files.size) throw new Error('No views defined in ' + workspace);
    mkdirSync(out, { recursive: true });
    for (const [file, content] of files) writeFileSync(join(out, file), content);
    // A stale numbered view would otherwise slip into a wildcard such as HostSupport*.
    for (const file of readdirSync(out)) {
      if (/^likec4-[\w-]+\.mmd$/.test(file) && !files.has(file)) unlinkSync(join(out, file));
    }
    return files.size;
  } finally {
    await project.dispose();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const count = await exportViews(join(here, '../../docs/architecture/c4'), join(here, '../build/c4'));
  console.log('Exported ' + count + ' LikeC4 views.');
}
