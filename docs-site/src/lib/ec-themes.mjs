/* Syntax themes for Expressive Code: restact-site's quiet palette (its src/lib/shiki-theme.mjs).
   The signal colour lights keywords only; strings, constants, functions and property names are ink;
   everything else is ink-2, comments ink-3. Expressive Code resolves colours when it renders, so
   each scheme gets literal hex values from the shared CSS tokens. */
import { ExpressiveCodeTheme } from '@astrojs/starlight/expressive-code';
import { colors } from './theme-colors.mjs';

function syntax(tokens) {
  return {
    ink: tokens['--ink'], ink2: tokens['--ink-2'], ink3: tokens['--ink-3'],
    signal: tokens['--signal'], bg: tokens['--sunk'],
  };
}

export const palette = { dark: syntax(colors.dark), light: syntax(colors.light) };

/** @param {'dark' | 'light'} type */
function make(type) {
  const c = palette[type];
  return new ExpressiveCodeTheme({
    name: `restact-${type}`,
    type,
    colors: { 'editor.background': c.bg, 'editor.foreground': c.ink2 },
    settings: [
      { settings: { foreground: c.ink2 } },
      { scope: ['comment', 'punctuation.definition.comment'], settings: { foreground: c.ink3 } },
      {
        scope: [
          'keyword', 'storage', 'storage.type', 'storage.modifier', 'keyword.control', 'keyword.other',
          'keyword.operator.new', 'keyword.operator.expression', 'keyword.operator.word',
          'keyword.operator.logical.python',
        ],
        settings: { foreground: c.signal },
      },
      { scope: ['keyword.operator', 'punctuation', 'meta.brace'], settings: { foreground: c.ink2 } },
      {
        scope: [
          'string', 'constant', 'constant.numeric', 'entity.name.function', 'support.function',
          'meta.function-call', 'support.type.property-name', 'entity.name.tag', 'markup.heading',
        ],
        settings: { foreground: c.ink },
      },
      { scope: ['source.json string'], settings: { foreground: c.ink2 } },
      {
        scope: ['source.json support.type.property-name', 'source.json string.json support.type.property-name'],
        settings: { foreground: c.ink },
      },
      {
        scope: ['entity.name.type', 'support.type', 'support.class', 'variable', 'variable.parameter'],
        settings: { foreground: c.ink2 },
      },
    ],
  });
}

export const ecThemes = [make('dark'), make('light')];
