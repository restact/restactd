// Refresh the checked-in theme from a trusted local restact-site checkout.
// A normal docs build uses these files directly and needs no sibling repository.
import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';

const source = process.argv[2];
if (!source) throw new Error('Usage: node scripts/sync-theme.mjs <restact-site directory>');
const read = path => readFileSync(resolve(source, path), 'utf8');
const theme = read('src/scripts/theme.js');
if (/<\/script/i.test(theme)) throw new Error('theme.js cannot contain a closing script tag');

const files = {
  'src/styles/tokens.css': read('src/styles/tokens.css'),
  'src/components/Wordmark.astro': read('src/components/Wordmark.astro'),
  'src/components/ThemeSelect.astro': read('src/components/ThemeToggle.astro'),
  'public/favicon.svg': read('public/favicon.svg'),
  // Inline before first paint. The main site replaces this marked script when serving /docs/.
  'src/components/ThemeProvider.astro': '<script is:inline data-restact-theme>\n' + theme.trimEnd() + '\n</script>\n',
};

for (const [file, contents] of Object.entries(files)) {
  writeFileSync(new URL('../' + file, import.meta.url), contents);
}
