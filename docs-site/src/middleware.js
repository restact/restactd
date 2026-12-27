/* Starlight outputs dark HTML. Serve light as the no-JavaScript fallback, including
   syntax highlighting. ThemeProvider applies a saved choice or the OS preference before paint. */
import { defineMiddleware } from 'astro:middleware';

export const onRequest = defineMiddleware(async (_context, next) => {
  const response = await next();
  if (!response.headers.get('content-type')?.startsWith('text/html')) return response;
  const html = await response.text();
  return new Response(html.replace(/(<html\b[^>]*?\sdata-theme=")dark(")/, '$1light$2'), {
    status: response.status,
    statusText: response.statusText,
    headers: response.headers,
  });
});
