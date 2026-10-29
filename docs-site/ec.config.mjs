import { defineEcConfig } from '@astrojs/starlight/expressive-code';

// Options that cannot be serialized live here rather than in astro.config.mjs.
export default defineEcConfig({
  // Shiki stops tokenizing a line after 500 ms and colours the rest of it with the last token, so a
  // build on a loaded machine could ship a wrongly highlighted line. Expressive Code has no option
  // for the limit; a transformer raises it on the options it hands to Shiki.
  shiki: {
    transformers: [
      {
        name: 'restact-tokenize-time-limit',
        preprocess(_code, options) {
          options.tokenizeTimeLimit = 10_000;
        },
      },
    ],
  },
});
