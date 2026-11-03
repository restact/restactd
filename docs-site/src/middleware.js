/* Light is the default, as on restact.org (#902). Starlight's Page.astro writes
   `<html data-theme="dark">` into every page, and ThemeProvider replaces it before first paint
   with the stored choice, else light. Without JavaScript nothing replaces it, so this rewrites the
   served attribute to light: a reader without JavaScript gets the light theme, Expressive Code's
   syntax colours included, rather than dark. It runs at build time for the prerendered pages. */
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
