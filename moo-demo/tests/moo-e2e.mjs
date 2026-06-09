#!/usr/bin/env node
// moo-e2e.mjs — multi-user browser end-to-end test for the REST/ACT MOO SPA.
// Drives TWO independent browser contexts (Ari and Bex) against a running host
// and asserts that one player's actions appear in the other's live transcript —
// the real multiplayer path (identity switch -> join -> command -> events poll).
//
// Requires Playwright:  npm i -D playwright && npx playwright install chromium
// Assumes the host is already seeded + serving (moo-demo/scripts/run.sh).
//
// Usage:  node moo-demo/tests/moo-e2e.mjs            (headless)
//         MOO_URL=http://127.0.0.1:8080/moo node moo-demo/tests/moo-e2e.mjs
import { chromium } from 'playwright';

const URL = process.env.MOO_URL || 'http://127.0.0.1:8080/moo';
let failures = 0;
const ok = (m) => console.log('  \x1b[32mPASS\x1b[0m ' + m);
const bad = (m) => { failures++; console.log('  \x1b[31mFAIL\x1b[0m ' + m); };

async function enter(browser, label) {
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  await page.goto(URL);
  await page.waitForSelector('#gateIds .id');
  // pick the identity whose label matches
  await page.locator('#gateIds .id', { hasText: label }).first().click();
  await page.waitForSelector('#gate', { state: 'hidden' });
  await page.waitForFunction(() => /The /.test(document.querySelector('#scroll')?.textContent || ''));
  // The sidebar sections are collapsible <details>; open them all so the catalog,
  // @program form, and sandbox controls are interactable in this test.
  await page.evaluate(() => document.querySelectorAll('details.card').forEach(d => (d.open = true)));
  return { ctx, page };
}
const transcript = (page) => page.evaluate(() => document.querySelector('#scroll').textContent);
const type = async (page, text) => {
  await page.fill('#cmd', text);
  await page.press('#cmd', 'Enter');
  await page.waitForTimeout(400);
};

(async () => {
  console.log('==> launching two browser contexts against ' + URL);
  const browser = await chromium.launch();
  try {
    const ari = await enter(browser, 'Ari');   // identity label = in-world name
    const bex = await enter(browser, 'Bex');

    // Both should be in the same starting room (Living Room).
    (await transcript(ari.page)).includes('Living Room') ? ok('Ari sees the Living Room') : bad('Ari room');
    (await transcript(bex.page)).includes('Living Room') ? ok('Bex sees the Living Room') : bad('Bex room');

    // Ari says something; Bex's transcript should pick it up via the events poll.
    await type(ari.page, 'say knock knock');
    (await transcript(ari.page)).includes('You say, "knock knock"') ? ok('Ari sees her own line') : bad('Ari echo');
    await bex.page.waitForTimeout(1800);            // > poll interval
    (await transcript(bex.page)).includes('knock knock') ? ok('Bex receives Ari\'s say (multiplayer!)') : bad('Bex did not receive the say');

    // Bex live-authors a per-object verb via @program (bound to her player object,
    // moo/u/{id}), then runs it by name — the client direct-invokes the authored
    // verb on her player. The verb posts an emote to the room, so Ari sees it too.
    await bex.page.fill('#pv', 'moo/u/{id}:cheer');
    await bex.page.fill('#ps', 'function invoke(i){ var who=sub(); post(myRoom(who),"emote", nameOf(ppath(who))+" cheers!"); return { lines: ["You cheer!"] }; }');
    await bex.page.click('#deploy');
    await bex.page.waitForTimeout(700);
    (await bex.page.evaluate(() => document.querySelector('#progout').textContent)).includes('deployed') ? ok('Bex deployed moo/u/{id}:cheer') : bad('deploy failed');
    await type(bex.page, 'cheer');
    (await transcript(bex.page)).toLowerCase().includes('you cheer!') ? ok('Bex ran her live-authored verb by name') : bad('authored verb did not run');
    await ari.page.waitForTimeout(1800);
    (await transcript(ari.page)).includes('cheers!') ? ok('Ari sees Bex\'s authored-verb emote') : bad('authored emote not broadcast');

    // Regression (input-pinned): the command bar must stay within the viewport
    // and the transcript must SCROLL — not grow and shove the input off-screen
    // (the min-height:0 flexbox fix). Drive a long transcript, then check geometry.
    for (const c of ['look','look','who','inventory','look','look','examine here']) await type(ari.page, c);
    const g = await ari.page.evaluate(() => {
      const bar = document.querySelector('.inputbar').getBoundingClientRect();
      const s = document.querySelector('#scroll');
      return { barBottom: bar.bottom, vh: window.innerHeight,
               scrolls: s.scrollHeight > s.clientHeight + 1 };
    });
    g.barBottom <= g.vh + 1 ? ok('command bar stays in the viewport after many commands') : bad(`input bar off-screen (bottom=${Math.round(g.barBottom)} > vh=${g.vh})`);
    g.scrolls ? ok('transcript scrolls instead of growing') : bad('transcript not scrolling (will push input off-screen)');

    // Self-describing API (B1): the verb catalog renders from /.well-known/restact.
    const verbCount = await ari.page.locator('#verbs .verb').count();
    verbCount > 0 ? ok(`verb catalog renders ${verbCount} verbs from discovery`) : bad('verb catalog empty');

    // Inheritance/override (ADR-0005): looking at the room resolves the
    // moo/room:look PROTOTYPE override; the resolution marker is in the transcript.
    (await transcript(ari.page)).includes('resolved moo/room:look')
      ? ok('look shows the ancestor-walk resolution (moo/room:look override)')
      : bad('inheritance resolution marker missing');

    // Bespoke per-object verb: the cockatoo carries its own :poke, discovered and
    // dispatched against the direct object (Ari is still in the Living Room).
    await type(ari.page, 'poke cockatoo');
    (await transcript(ari.page)).includes('You poke')
      ? ok('poke runs the cockatoo\'s bespoke per-object verb') : bad('poke did not run');

    // Property-value inheritance (ADR-0031): examine shows the aura default that
    // every thing inherits from the root declaration until it stores its own.
    await type(ari.page, 'examine cockatoo');
    (await transcript(ari.page)).includes('unremarkable presence')
      ? ok('examine shows the inherited property default (ADR-0031)') : bad('aura default not shown');

    // async-operations (ADR-0031 hardening): "ritual" → 202 Accepted + a polled
    // /operations/{id} that completes (the MOO forked/suspended-task analogue).
    await type(ari.page, 'ritual cockatoo');
    await ari.page.waitForTimeout(1200);
    { const t = await transcript(ari.page);
      (t.includes('202') && /ritual.*complete|completes/.test(t))
        ? ok('async ritual: 202 accepted, polled to completion') : bad('async ritual did not complete'); }

    // The adversary's playground: deploying + running a hostile verb is safely
    // contained. Click the infinite-loop attack and assert the host kills it.
    await ari.page.click('#sandbox [data-sb="loop"]');
    await ari.page.waitForTimeout(2800);
    (await ari.page.evaluate(() => document.querySelector('#sandout').textContent)).includes('CONTAINED')
      ? ok('sandbox: an infinite-loop upload is metered + contained') : bad('sandbox attack not contained');

    // Example library: click a premade example → form fills; toggle language →
    // the source swaps to that tier; toggle back, deploy, and run it by name.
    await ari.page.locator('#examples .ex', { hasText: 'guestbook' }).click();
    await ari.page.waitForTimeout(150);
    /function invoke/.test(await ari.page.inputValue('#ps')) ? ok('clicking an example chip fills the editor (JS)') : bad('example chip did not fill the form');
    await ari.page.selectOption('#pl', 'text/x-python');
    await ari.page.waitForTimeout(150);
    /def invoke/.test(await ari.page.inputValue('#ps')) ? ok('switching language rewrites the example to Python') : bad('language switch did not swap the source');
    await ari.page.selectOption('#pl', 'text/javascript');
    await ari.page.waitForTimeout(150);
    await ari.page.click('#deploy');
    await ari.page.waitForTimeout(800);
    (await ari.page.evaluate(() => document.querySelector('#progout').textContent)).includes('deployed') ? ok('deployed the example verb') : bad('example deploy failed');
    await type(ari.page, 'guestbook hello from ari');
    await type(ari.page, 'guestbook');
    (await transcript(ari.page)).includes('hello from ari') ? ok('ran the example by name (guestbook signed + read back)') : bad('example verb did not run by name');

    // Verbs are objects (B2): @show reads a verb's code/policy/meta.
    await type(ari.page, '@show events:post');
    (await transcript(ari.page)).includes('policy:') ? ok('@show prints a verb\'s meta + policy') : bad('@show did not render verb properties');

    // Reactive profile (ADR-0039): Bex authors a GENERAL onChange hook on her OWN
    // object; it runs as Bex (registrant authority) whenever her object is written
    // and leaves a greeting Ari then sees — "your code runs when your object
    // changes". Bex moving self-writes her `location`, which fires the hook.
    await bex.page.fill('#pv', 'moo/u/player2:onChange');
    await bex.page.fill('#ps', 'function invoke(input){ sp("greeting","Bex was here, and her code ran."); return {ok:true}; }');
    await bex.page.click('#deploy');
    await bex.page.waitForTimeout(700);
    await type(bex.page, 'north');      // self-writes location -> fires Bex's onChange (sets greeting)
    await bex.page.waitForTimeout(400);
    await type(ari.page, 'look bex');   // shows the greeting the hook left
    (await transcript(ari.page)).includes('Bex was here') ? ok('onChange reactive profile ran as the owner') : bad('onChange profile greeting not shown');

    // Presence is pushed over SSE (C): the live indicator connects.
    const live = await ari.page.evaluate(() => document.querySelector('#live')?.classList.contains('on'));
    live ? ok('SSE live indicator connected (presence pushed, not polled)') : bad('SSE not connected');

    // Regression: a BARE exit name walks you through it. The room advertises
    // "Exits: north."; typing "north" (not just the "n" abbreviation or "go north")
    // must move you, not error with I-don't-understand. Ari is still in the Living
    // Room, whose north exit opens onto The Garden.
    await type(ari.page, 'north');
    const afterNorth = await transcript(ari.page);
    (afterNorth.includes('You go north.') && afterNorth.includes('The Garden') && !/I don't understand "north"/.test(afterNorth))
      ? ok('bare exit name "north" moves you (== go north)')
      : bad('bare exit name did not move (still "I don\'t understand")');

    // Regression: "page <who> <message>" has no preposition, so moo:parse lumps the
    // recipient + message into dobj. doPage must peel the recipient off the front,
    // not treat "bex pssst …" as one player name (which errored "No such player").
    // The page is delivered to the recipient's OWN SSE topic, so Bex receives it.
    await type(ari.page, 'page bex pssst over here');
    const aPage = await transcript(ari.page);
    (aPage.includes('You page Bex') && !aPage.includes('No such player'))
      ? ok('page <who> <message> resolves the recipient (not "No such player")')
      : bad('page command did not resolve the recipient');
    await bex.page.waitForTimeout(1000);
    (await transcript(bex.page)).includes('pssst over here') ? ok('paged player receives it over their own SSE topic') : bad('page not delivered to recipient');

    await ari.ctx.close(); await bex.ctx.close();
  } finally {
    await browser.close();
  }
  console.log(failures ? `\n\x1b[31m${failures} failed\x1b[0m` : '\n\x1b[32mall e2e checks passed\x1b[0m');
  process.exit(failures ? 1 : 0);
})().catch(e => { console.error(e); process.exit(2); });
