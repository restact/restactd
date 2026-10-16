# REST:ACT — visual identity (2026-10-15)

**Status: adopted.** This is the identity for restact.org and the protocol's own surfaces (README,
docs, the draft's site). Nothing in the code or the spec is renamed by this document. It lands the
SVG assets under [`docs/images/`](../images/) and a self-contained brand board,
[`restact-brand-board.html`](restact-brand-board.html), which renders every decision below in both
colour schemes. Read the board first; this file is the record of _why_, and the numbers. The
options that led here are in [`restact-identity-exploration.md`](restact-identity-exploration.md);
the design canvas sources are in [`canvas/`](canvas/) (the chosen mark is
`canvas/MarkRisingDashed.dc.html`).

## 1. The name

- Written **REST:ACT**: capitals, one colon, no spaces. Not `REST/ACT` (the previous spelling),
  `/REST:ACT`, `Rest:Act` or `RestAct`.
- **The colon is the protocol.** It is the one character REST:ACT adds to a URL — draft §5.1,
  `segment = name [ ":" verb ]` — so the name reads the way a request does: the noun, the joint,
  the verb.
- **A name, not a path.** There is no leading slash. A leading slash weighed the name to the left,
  read as a chat slash-command at the start of a sentence, and would have claimed to be a path in
  which `ACT` is not a legal verb (§5.1: a verb starts a–z). Without it the name makes no grammar
  claim, and it is spelled the same in the logo and in prose.
- **One name.** Presentation verbs are an optional extension of REST:ACT and carry no name of
  their own: they are "REST:ACT presentation verbs" (Chris, 2026-10-15). An earlier draft of this
  record proposed `REST:VIEW`; it was dropped, and "REST/ACT/VIEW" is retired too.
- **Machine names mostly do not change:** `restact`, `restact.org`, `draft-byrd-restact-protocol`.
  Search engines and handles drop the punctuation either way. The one exception is the reference
  host, which becomes `restactd` (crate, binary, image and repo; Chris, 2026-10-15, stackumi/restact#346).
- Changing the prose from REST/ACT to REST:ACT across the README, spec, docs, plugins and
  stackumi's docs is a separate change, tracked in
  [stackumi/restact#346](https://github.com/stackumi/restact/issues/346). This document does not
  start it.

## 2. Relationship to stackumi

stackumi is built on REST:ACT, and the two identities are designed as one family with two lights.

**Shared with stackumi:** slate grounds and a three-weight ink ramp (the light-scheme values are
identical; the dark ones are a slightly cooler slate); rounded plates with corners about a quarter
of the side; the one-light rule; sans for what people write and mono for what the wire says; the
4 px left rule for tone; and stackumi's motion curve, 420 ms duration and 60 ms stagger.

**Never shared:** topaz, the rising plate stack and Sora stay stackumi's. REST:ACT's light is
signal cyan, its plates lie in a plane, and its display face is Space Grotesk.

**Mirror images, by design.** stackumi lights its _first_ word, `stack`, the platform. REST:ACT
lights its _last_, `ACT`, the verb. stackumi's plates climb to the upper right; REST:ACT's rise
straight up out of a plane.

## 3. The mark

**A plane of four tiles. The two on the vertical axis have risen into a colon, lit; their places
stay on the plane as dashed outlines.**

- The plane is REST: objects with addresses and data. The lit colon is ACT: verbs rising out of the
  data. The data never moves; its place is held while the verb runs.
- Nothing in the mark repeats the name. The colon is built from the plane's own tiles, not typed.

**Construction** (64-unit grid; values as in the asset files):

| Part | Spec |
|---|---|
| Tile | a 12u square, corner radius 3u (stackumi's ¼), drawn with the 2:1 isometric transform `matrix(1 .5 -1 .5 x y)`, where (x, y) is the tile's top vertex |
| Plane tiles | top vertices (18, 33) and (46, 33); fill `#1a242a`, hairline `#36444d` at 0.9u |
| Places | top vertices (32, 26) and (32, 40); no fill, `#4a5963` at 0.9u, dashed 1.6/1.6 |
| Risen tiles | back tile lifted 14u (top vertex 32, 12), front tile lifted 12u (32, 28); slabs 4u thick |
| Slab colours | top `#56d5c9` (signal); walls split at x = 32, left `#2a9e93`, right `#1f7a72` |
| Colon gap | at 14u/12u the tiles' points would meet; the 3u corners open about 1.8u between them |

**Light scheme:** tiles `#ffffff` with a `#b3bfc8` hairline, places `#8a97a1`, slab top
`#2fb3a6`, walls `#138a7f` / `#0c6d64`.

**Sizes.** The full mark is used from 40 px up (at 40 px the dashes take a heavier stroke). Below
40 px use the **favicon cut**: a slate ground tile, no hairlines and no dashed places, with the
colon opened to 15u/11u so the gap survives at 16 px.

**Never:** a lit plane tile; more than two risen tiles; a second colour on the tiles; the colon
moved off the vertical axis or tilted; sharp corners; dashed places on the favicon; topaz.

## 4. The wordmark

- **Space Grotesk Bold**, tracking −0.035 em, shaped with HarfBuzz from the font's own kerning and
  converted to outlines. The assets never contain live text.
- **REST and the colon in ink; ACT in signal.** The wordmark has one light, and it is the verb.
  On light grounds ACT is `#0d7a70`.
- **Lockup:** the mark at 1.55 × the cap height, centred on the cap height; a gap of 0.42 × the cap
  height; clear space at least half the cap height on every side.
- **Next to the mark, the colon stays ink.** The mark already carries the lit colon, and a lit
  colon in the word as well would make two.
- **In running text** the name is plain text in the surrounding face, with no colour.

## 5. Colour

| Role | Dark | Light | Rule |
|---|---|---|---|
| Ground | `#0d1418` | `#f4f6f8` | the ground everything sits on |
| Surfaces | `#141c21` · `#1a242a` | `#ffffff` · `#e9edf1` | raised panels, then the mark's tiles |
| Lines | `#26323a` · `#36444d` | `#d5dce2` · `#b3bfc8` | hairlines; the strong one edges tiles and controls |
| Ink | `#e7edf0` · `#a3b0b8` · `#8794a0` | `#14212a` · `#45525e` · `#57646f` | three weights, one hue |
| Signal, the verb | `#56d5c9` | `#0d7a70` text/stroke · `#2fb3a6` mark top | the risen tiles, ACT, links, focus, the primary action, GET |
| Action | `#f2906f` | `#b8461f` | POST method tags only |
| Semantics | `#63cc9a` · `#eaa24e` · `#ec7373` | derived | good / warning / danger, stackumi's, as a 4 px left rule |

**The one-light rule.** Signal marks the verb and what is primary, focused or live, and nothing
else. A screen has as many lit things as it has live or primary things, usually one. The lockup
has exactly two (the risen tiles and ACT), and they are the same thing said twice.

Contrast (WCAG 2.x relative luminance, computed from the hex values):

| Pair | Dark | Light |
|---|---|---|
| ink on ground | 15.72 | 15.14 |
| soft ink on ground | 8.37 | 7.39 |
| faint ink on raised surface | 5.09 | 6.07 |
| signal on ground | 10.40 | 4.80 |
| signal on surface | 9.65 | 5.20 |
| action on ground | 7.96 | 4.93 |
| text on the signal fill (buttons) | 9.26 (`#062320`) | 5.20 (white) |

The light signal is `#0d7a70`, not the `#0f8076` the exploration boards used: `#0f8076` came in at
4.44 : 1 on the light ground, under the 4.5 : 1 floor for body text.

## 6. Typography

1. **Space Grotesk** (brand voice): 700 for the wordmark and headlines, 400/500 for body copy on
   restact.org.
2. **JetBrains Mono** (the wire): routes, verbs, methods, status codes, counts, code, and the
   spec's normative keywords (`MUST`).

stackumi's product never loads either face, and REST:ACT never loads Sora.

## 7. Motion

One movement, and no others.

- **The rise.** When a verb is invoked or deployed, the back tile rises from its place first and
  the front tile follows 60 ms later: 420 ms, `cubic-bezier(0.2, 0.8, 0.2, 1)`, then both settle.
  It plays once per event. It never loops and never plays on hover.
- Under `prefers-reduced-motion: reduce` nothing moves; the mark is complete at rest.

## 8. Voice

Plain and exact. Use the protocol's own nouns (verb, function, action, object), say what the
system does, and assume the reader is an engineer.

| Say | Don't |
|---|---|
| Every noun can act. | Supercharge your API with AI. |
| REST:ACT · REST:ACT presentation verbs | REST/ACT · /REST:ACT · Rest:Act · RestAct · REST:VIEW |
| Assume every upload is hostile. It doesn't matter. | Military-grade security. |
| A verb starts with no access and gets only what it declares. | Plugins that just work. |

## 9. Assets

The SVGs are rects and paths only, with no fonts, filters, rasters or scripts; the mark uses one
`clipPath` to split the slab walls. The one PNG is a 2× render of the README lockup, for places
that do not render SVG.

| File | What |
|---|---|
| `docs/images/restact-mark.svg` | the mark, for dark grounds |
| `docs/images/restact-mark-light.svg` | the mark, for light grounds |
| `docs/images/restact-wordmark.svg` | lockup on a slate plate with a hairline edge, 64 px tall (cap height 34) — the README form, as stackumi’s |
| `docs/images/restact-wordmark.png` | the same at 2× (641 × 128), shown at the top of `README.md` at 320 × 64 |
| `docs/images/restact-wordmark-light.svg` | lockup on a transparent ground, for light pages |
| `docs/images/restact-favicon.svg` | the favicon cut on a slate tile |

## 10. What changes, in this order

1. **Assets**: this change.
2. **restact.org / restact.dev placeholder**: done in
   [`stackumi/restact-site`](https://github.com/stackumi/restact-site), built the same way as the
   stackumi.com placeholder (one static Astro page with the mark and wordmark, `noindex`).
3. **restact.org, the real site**: built from the A′ homepage on the canvas
   (`canvas/AddressHome.dc.html`), with this mark and the ACT-lit wordmark in place of the older
   ones those boards still show, and without the board's `REST:VIEW` navigation label (§1).
4. **README**: done — the PNG lockup at the top of `README.md`.
5. **The rename**: REST/ACT → REST:ACT in prose across the README, the spec and the draft's title,
   the docs, `plugins/`, and stackumi's docs; `restact-host` → `restactd`; the spec documents move
   to a private `restact-specs` repo. Tracked in
   [stackumi/restact#346](https://github.com/stackumi/restact/issues/346).

## 11. How the assets were produced

Space Grotesk Bold (Google Fonts, v22 static TTF) was shaped with HarfBuzz (uharfbuzz 0.56) using
the font's kerning at −35/1000 em tracking, and each glyph was drawn to SVG path data with
fontTools 4.67 at 64 px, with coordinates rounded to 0.001. The mark is the hand-specified geometry
in §3, written as rects under the isometric matrix. The generator was a one-off and is not
committed; the numbers above and in the files are the source of truth.
