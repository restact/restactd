// Expressive Code needs literal colors at build time. Read the same CSS as the browser.
import { readFileSync } from 'node:fs';

const read = file => readFileSync(new URL('../styles/' + file, import.meta.url), 'utf8');
const css = (read('tokens.css') + '\n' + read('theme.css')).replace(/\/\*[\s\S]*?\*\//g, '');

export const colors = { light: {}, dark: {} };
for (const [, selector, body] of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
  if (!selector.includes(':root')) continue;
  const scheme = selector.match(/data-theme=['"](light|dark)['"]/)?.[1];
  for (const [, name, hex] of body.matchAll(/(--[\w-]+)\s*:\s*(#[\da-f]{6})\s*;/gi)) {
    if (!scheme || scheme === 'light') colors.light[name] = hex;
    if (!scheme || scheme === 'dark') colors.dark[name] = hex;
  }
}
