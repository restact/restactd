import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const source = (file) => readFileSync(new URL('../src/' + file, import.meta.url), 'utf8');
const key = 'restact-theme';

function page(dark, saved) {
  const storage = new Map(saved ? [[key, saved]] : []);
  const system = Object.assign(new EventTarget(), { matches: dark });
  const window = Object.assign(new EventTarget(), {
    matchMedia: (query) => query === '(prefers-color-scheme: dark)' ? system : undefined,
  });
  const root = { dataset: {}, classList: new Set() };
  const toggle = Object.assign(new EventTarget(), {
    setAttribute(name, value) { this[name] = value; },
  });
  const document = Object.assign(new EventTarget(), {
    documentElement: root,
    querySelector: () => null,
    querySelectorAll: (selector) => selector === '[data-theme-toggle]' ? [toggle] : [],
  });
  const localStorage = {
    getItem: (k) => storage.get(k) ?? null,
    setItem: (k, v) => storage.set(k, v),
    removeItem: (k) => storage.delete(k),
  };
  const provider = source('components/ThemeProvider.astro');
  const start = provider.indexOf('>', provider.indexOf('<script')) + 1;
  const script = provider.slice(start, provider.indexOf('</script', start));
  runInNewContext(script, { window, document, localStorage });
  document.dispatchEvent(new Event('DOMContentLoaded'));
  return { system, window, storage, toggle, dataset: root.dataset };
}

test('theme follows the OS again after toggling back to its current scheme', () => {
  const { dataset, toggle, system, storage } = page(true);
  assert.equal(dataset.theme, 'dark');
  toggle.dispatchEvent(new Event('click'));
  assert.equal(dataset.theme, 'light');
  assert.equal(storage.get(key), 'light');
  assert.match(toggle['aria-label'], /dark/i);
  toggle.dispatchEvent(new Event('click'));
  assert.equal(dataset.theme, 'dark');
  assert.equal(storage.has(key), false);
  system.matches = false;
  system.dispatchEvent(new Event('change'));
  assert.equal(dataset.theme, 'light');
});

test('saved theme wins over OS changes and syncs across tabs and page restores', () => {
  const { dataset, system, window, storage } = page(false, 'dark');
  assert.equal(dataset.theme, 'dark');
  system.matches = true;
  system.dispatchEvent(new Event('change'));
  system.matches = false;
  system.dispatchEvent(new Event('change'));
  assert.equal(dataset.theme, 'dark');
  storage.delete(key);
  window.dispatchEvent(Object.assign(new Event('storage'), { key }));
  assert.equal(dataset.theme, 'light');
  storage.set(key, 'dark');
  window.dispatchEvent(Object.assign(new Event('pageshow'), { persisted: true }));
  assert.equal(dataset.theme, 'dark');
});

test('docs use the restact.org palette and Public Sans for body text', () => {
  const css = source('styles/tokens.css').replace(/\/\*[\s\S]*?\*\//g, '');
  const colors = {};
  for (const [, scheme, block] of css.matchAll(/\[data-theme\s*=\s*['"]?(light|dark)['"]?\s*\]\s*\{([^{}]*)\}/g)) {
    for (const [, token, value] of block.matchAll(/--(ground|ink|signal|brand)\s*:\s*(#[\da-f]+)/gi)) {
      (colors[scheme] ??= {})[token] = value.toLowerCase();
    }
  }
  assert.deepEqual(colors, {
    light: { ground: '#ffffff', ink: '#10131c', signal: '#2349ed', brand: '#2349ed' },
    dark: { ground: '#10131c', ink: '#f3f5ff', signal: '#92abff', brand: '#3458eb' },
  });
  assert.match(css, /--font-sans\s*:\s*['"]?Public Sans\b/i);
});
