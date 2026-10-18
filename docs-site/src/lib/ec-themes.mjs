/* Syntax themes for Expressive Code: restact-site's quiet palette (its src/lib/shiki-theme.mjs).
   The signal colour lights keywords only; strings, constants, functions and property names are ink;
   everything else is ink-2, comments ink-3. Expressive Code resolves colours when it renders, so
   each scheme gets literal hex values (the same ones as theme.css §1) rather than CSS variables. */
import { ExpressiveCodeTheme } from '@astrojs/starlight/expressive-code';

export const palette = {
  dark: { ink: '#e7edf0', ink2: '#a3b0b8', ink3: '#8794a0', signal: '#56d5c9', bg: '#0b1114' },
  light: { ink: '#14212a', ink2: '#45525e', ink3: '#57646f', signal: '#0d7a70', bg: '#ffffff' },
};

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
