# REST:ACT — identity exploration (2026-10-15)

**Status: closed. The decision is recorded in
[`restact-visual-identity.md`](restact-visual-identity.md)** (direction A′, the name REST:ACT,
mark 7c with dashed places, ACT lit in the wordmark). This file keeps the options that led there,
so a later change can see what was already tried and why it lost.

The designs are on the Design canvas *REST/ACT Visual Identity*, which is private until it is
shared from its Share menu. Its sources are copied under [`canvas/`](canvas/); the `.dc.html` files
render in the Design canvas, not standalone. Each of the four directions has two artboards: an
**identity board** (mark, wordmark, colour, type, parts) and a **restact.org homepage**, a fluid
page that reflows at phone width.

## What every direction shares with stackumi

stackumi (`stackumi/docs/design/stackumi-visual-identity.md`) is built on REST/ACT, so the two
should read as one family with two lights. Every direction keeps:

- **Slate grounds and a three-weight ink ramp** in stackumi's family (`#0f1519` / `#e8ecef` and
  near neighbours), and stackumi's light scheme (`#f4f6f8`–`#ffffff`, ink `#121c24`) where a
  direction is light.
- **Rounded tiles at stackumi's corner ratio** (~15/64) as the mark's container.
- **The register rule:** sans for what people write, mono for what the wire says (routes, verbs,
  status codes, counts).
- **One lit thing per screen**, and the 4 px left rule for tone instead of tinted grounds. In D,
  the good/warning/danger colours are stackumi's own semantics: `#63cc9a` · `#eaa24e` · `#ec7373`.

and never takes **topaz, the plate stack, or Sora**. Those stay stackumi's. REST/ACT draws with
**characters and strokes** (slash, colon, brackets), and each direction picks its own light and
display face.

## A · Signal — the slash addresses, the colon invokes

- **Idea.** The protocol in two characters: `/v1/docs/123:wordCount`. The slash addresses the
  noun; the colon is the joint where data becomes behaviour, so the colon carries the light.
- **Mark.** 64-unit tile (r15), a 7u round-capped slash in ink, a colon of two 9×9 r2.6 squares in
  signal cyan. Below 24 px the tile loses its hairline and the colon goes solid.
- **Wordmark.** Space Grotesk Bold, −0.02em, slashes lit: `REST/ACT`, `REST/ACT/VIEW`.
- **Colour.** Ground `#0d1418` · `#141c21` · `#1a242a`; ink `#e7edf0` · `#a3b0b8` · `#8794a0`;
  **signal `#56d5c9`** (10.3 : 1 on ground; links, focus, primary, the colon, GET); **action
  `#f2906f`** (POST method tags only).
- **Type.** Space Grotesk (display and body) · JetBrains Mono (the wire).
- **Homepage.** "Every address can act." A request-anatomy hero, the one-move-on-top-of-REST
  breakdown, four properties, a VIEW JSON → rendered card, and a `counter.js` deploy.
- **Best if** restact.org should feel like stackumi's closest sibling: same slate, a cool light
  where stackumi has a warm one.

## A′ · REST:ACT — noun, colon, verb (Signal, renamed)

A's identity with the name spelled **REST:ACT**. It sits beside A on the canvas. Tweaks switch
between `REST:ACT` and `/REST:ACT`, and between upper and lower case.

- **Why the colon.** The colon is the one character the protocol adds to a URL
  (`segment = name [ ":" verb ]`, draft §5.1), and the name now carries it: the noun, the joint,
  the verb. REST/ACT used the slash, which on the wire only separates path segments and in prose
  reads as "and/or".
- **Why no leading slash.** `/REST:ACT` was tried and dropped. All the weight sits on the left. At
  the start of a sentence it looks like a chat slash-command. As a path it is also not a valid
  request, because §5.1's `verb = lalpha …` requires a verb to start a–z (`/rest:act` would be
  valid). Without the slash, REST:ACT is a name rather than a path, so it makes no grammar claim.
  The same spelling then works in the logo and in prose.
- **Family.** `REST:ACT` (the protocol) and `REST:VIEW` (presentation verbs). REST/ACT/VIEW put
  VIEW *under* ACT; in the spec a view is a sibling, a function verb that returns a UI document.
  "REST/ACT/VIEW" appears nowhere in `spec/`, so renaming it there costs nothing.
- **Mark.** The colon alone, lit: two 14×14 r4 squares on A's tile. A's slash-and-colon tile stays
  available as an icon for the wire.
- **Homepage.** "Every noun can act." The hero aligns `REST : ACT` over three real requests on the
  colon, so the name and the wire visibly share one shape.
- **Cost of the rename.** Prose across the README, spec, docs and stackumi's docs says REST/ACT.
  The domain, crate, package and draft file names (`restact`, `draft-byrd-restact-protocol`) keep
  working unchanged.

### Four marks for REST:ACT

A's slash-and-colon tile is too close to Slashdot's "/." on a teal square. These four marks
replace it, and none of them puts a slash beside dots. All four keep A's slate tile (64u, r15),
signal cyan (`#56d5c9`; `#0f8076` on light grounds), Space Grotesk and the one-light rule. None
uses stackumi's topaz, rising plate stack or Sora. Each has a detail board on the canvas
(construction, dark and light lockups, 64/40/24/16 px, beside stackumi).

1. **Rest · Act.** A colon of two 14u squares: the upper one an outline (the noun, at rest), the
   lower one lit (the verb). Read top to bottom it spells the name. The wordmark's colon can take
   the same two states. It is the simplest of the four and holds at 16 px, though a ring over a
   dot can read as a toggle.
2. **Noun : Verb.** A slate plate, an ink colon and a lit plate (a 22% wash and a 1.8u line, the
   way stackumi lights its top plate). This is the closest family tie, and it balances like the
   name. It can read as "1:1", and below 24 px the colon drops out.
3. **Cell.** A lit colon inside a rounded cell (stroke 5u, r12) open only at the upper-right corner,
   the corner stackumi's deployed functions land from. It tells the deny-by-default story.
   Tiled, it is the busiest of the four, and its opening must stay at least 2 px wide at 16 px.
4. **Monogram.** "R:A" in Space Grotesk Bold with the colon lit, shipped as outlines. It is
   unmistakable but says the least, and below 32 px it needs a colon-only cut.

### Four more marks, from stackumi's plates

Marks 1–4 repeat elements of the name (a colon, letters), which is redundant when the mark sits
beside the wordmark. These four use none. They start from what stackumi's mark is made of:
rounded plates with corners about a quarter of the side and a slate fill with a hairline edge,
exactly one plate lit (a wash and a line), and the upper right as the corner the stack rises to
and new plates land from. Each keeps those plates and the single light and changes the
arrangement to show what REST:ACT does. Lit plates use stackumi's wash-and-line treatment in signal
cyan; favicon cuts go solid on a slate ground, as stackumi's does.

5. **Nested** (stacked → nested). Three plates (56/36/18u), each inside the last and drifting
   toward the upper right; the innermost is lit. The layers are the host, the caller's authority
   and the verb's own grants. It uses the same parts as stackumi for the opposite purpose: stackumi
   assembles, REST:ACT confines. Watch: centred, nested rounded squares come close to Square's
   logo, so the drift must stay.
6. **Slot** (lands on → slots into). An L-shaped object plate with a lit 24u plate set into its
   upper-right corner behind a 4u gap: the verb is bound into its object yet sealed off from it.
   It has the boldest silhouette and holds at 16 px (gap widened to 1.2 px). Watch: if the gap
   closes it reads as an app icon's notification badge.
7. **Lift** (flat → in depth). An isometric field of address tiles; one lifts 18u out of the data
   plane as a lit slab and leaves its place outlined. Any address can act, and the field stays as
   it was. It is the most technical and dimensional of the four and animates naturally on invoke.
   Watch: the detail goes below 24 px, so it needs its own favicon drawing.
7b. **Lift, rising colon.** Mark 7 with the front tile lifted as well, but less than the back
   one. The back tile keeps Mark 7's 18u lift and the front tile rises 13u, so the two line up as
   a colon just clear of the plane (3u apart), each leaving its place outlined. Both lifts are
   Tweaks sliders on the board. The colon is built
   from the plane's own tiles, not typed, and reads as "the verb rises out of the data". It holds
   better than 7 at 16 px (two lit diamonds, the lower one just above a base). Because the colon
   is back, the lockup sets the wordmark's colon in ink so there is one lit colon per lockup (a
   Tweaks switch restores the lit one). Motion: the back tile rises first, the front one 60 ms
   later (stackumi's stagger), 420 ms.
7c. **Rising colon, rounded.** 7b at the lifts chosen by eye (back 14u, front 12u), with the
   outlined empty places removed and stackumi's corner language carried in. Every tile is a 12u
   rounded square with r 3u (stackumi's ¼ ratio) drawn with the 2:1 transform
   `matrix(1 .5 -1 .5 x y)`, so the corners become the soft curves of a plate seen at a slant.
   The slab walls are the swept outline, split at the centre line into the two side shades.
   Rounding the facing corners opens about 1.8u between the colon's tiles where 7b's points
   touched. The favicon cut opens the colon to back 15u and front 11u, so the gap survives at 16 px. Tweaks: back lift, front lift, corner radius, and a switch to show the empty places.
   **Selected (2026-10-15): 7c with dashed places**, with the wordmark lit the opposite way to
   stackumi's. stackumi lights its first word, the platform (`stack`); REST:ACT lights its last,
   the verb (`ACT`), in the colour of the risen tiles. REST and the colon stay ink, so the
   wordmark still has one light; `REST:VIEW` lights `VIEW` the same way. On light grounds `ACT`
   takes `#0f8076`. The board's Tweaks can switch the light to the colon or off for comparison.

   Two variants of 7c sit beside it on the canvas:
   - **7c · dashed places.** The two empty places return as rounded dashed outlines: the plane
     keeps a record of where the colon came from. The dashes hold down to 40 px with a heavier
     stroke; the 24 and 16 px cuts drop them.
   - **7c · solid plane.** The two places are drawn exactly like the other plane tiles, so the
     plane is a complete 2×2 field and the colon is a lit layer rising off it. The data never
     moves. The whole field holds at every size, but at a glance it reads closer to a generic
     "blocks" icon than the dashed version.
8. **Aperture** (plates → walls). Four slate plates in a pinwheel close in on a lit centre. The
   walls are capabilities, limits, quota and identity: the verb is sealed in, reached by nothing
   the host didn't grant. It is balanced and ownable and holds at 16 px. Watch: pinwheels are a
   familiar motif, and the centre must read as lit, not as a hole.

## B · Specification — a sealed cell, written like a standard

- **Idea.** Square brackets are the sandbox; the colon (the verb) is the only thing inside and
  the only colour. Light-first and document-shaped, with § numbering, the draft's real ABNF, and
  MUST/MUST NOT in the accent.
- **Mark.** Bracket strokes 5.5u with square ends; colon of two 8×8 squares in ultramarine. The
  favicon cut is an ink tile with white brackets and a `#8aa4ff` colon.
- **Wordmark.** IBM Plex Sans SemiBold, −0.015em, all ink, with an optional mono tag naming the
  document type (`PROTOCOL`, `DRAFT 00`, `HOST`).
- **Colour.** Paper `#f4f6f8`, sheet `#ffffff`, ink `#121c24` · `#43505b` · `#5a6772`;
  **ultramarine `#2147d0`** (7.3 : 1 on white; the verb, GET, links); **vermilion `#b8461f`**
  (5.3 : 1; POST and normative keywords). Dark scheme: stackumi's slate, ultramarine lifts to
  `#8aa4ff`.
- **Type.** IBM Plex Sans · IBM Plex Mono.
- **Homepage.** "A protocol for running strangers' code over HTTP." A metadata card (invoke,
  deploy, discover, guest contract), the draft's three design goals, §5.1 grammar, the draft's
  contents, REST/ACT/VIEW client obligations, and the reference host.
- **Best if** the first job of restact.org is credibility with standards and platform engineers.

## C · Planes — REST / ACT / VIEW as three layers on one address

- **Idea.** Data, behaviour and presentation as three planes on the same address. Makes the full
  REST/ACT/VIEW family the headline and gives every diagram a colour code.
- **Mark.** Three slanted bars (8u wide, 34u tall, slant 10 over 34, 14u pitch) in the plane
  colours, read left to right: data → behaviour → presentation. The mark always shows all three;
  the wordmark names as much of the family as the surface is about.
- **Wordmark.** Instrument Sans Bold, −0.025em; each slash takes the colour of the plane it opens.
- **Colour.** Ground `#0e1220` · `#151a2b` · `#1c2236`; ink `#e9ebf5` · `#a9afc6` · `#8b92ab`;
  **REST steel `#7fa6e8`**, **ACT mint `#5fd9a8`**, **VIEW violet `#b39cf4`**, all above 7 : 1 on
  the ground. A plane colour never stands alone; the plane is always named.
- **Type.** Instrument Sans · DM Mono.
- **Homepage.** "One address. Data, behavior, and the view." The hero stacks the three planes of
  one note (its JSON, its verbs, its rendered view), then explains each plane, the
  deploy → discover → render flow for a view verb, and a "built on REST/ACT" band for stackumi.
- **Best if** REST/ACT/VIEW is to be presented as a first-class part of the protocol family.

## D · Metered — every run on a budget, built for hostile uploads

- **Idea.** The slash drawn as a meter: five segments, three lit. Every run gets a fixed budget
  and stops at the line. The fill is fixed; it is a sign, not a gauge.
- **Mark.** Graphite tile; a 9u slash dashed 6.4/2 into five segments, the first three in budget
  orange.
- **Wordmark.** Martian Mono ExtraBold, −0.05em, slashes lit. The whole identity speaks in the
  system's voice; Hanken Grotesk carries long reading.
- **Colour.** Graphite `#111312` · `#1b1e1d`; ink `#ecefe9` · `#a7aea7` · `#8a918a`; **budget
  orange `#ff6a2b`** (6.5 : 1 on graphite; the used part of a budget, the primary action, a cut-off);
  stackumi's semantics for ok/warn/danger. One texture: the meter stripe, 10 on / 2 off.
- **Type.** Martian Mono · Hanken Grotesk.
- **Homepage.** "Run code from strangers. Safely." The hero shows a verb that never returns getting
  a `408 timeout`, then the capability table (granted / ambient / denied at deploy), the three
  meters with their real cut-off codes (`429 cpu-budget`, `408 timeout`, `507 memory-limit`),
  VIEW's text-only rendering, and a one-command start.
- **Best if** the security story ("assume every upload is hostile") should lead.

## Facts the designs rely on

Every route, status code, ceiling and grammar line on the homepages is taken from this repo:
`README.md` (tagline, quick start), `spec/draft-byrd-restact-protocol-00.md` (§1.1 goals, §5.1
ABNF, section titles), `spec/presentation-verbs.md` and `spec/registries/ui-catalog-nodes.md` (view
verbs, `role: "view"`, `page`/`grid`/`stat`/`card`, client obligations), `docs/http-api.md` (deploy
query shape, JS deploy), `host/src/http_util.rs` (limit error codes), and `CLAUDE.md` (server
ceilings: wall 30 000 ms, memory 512 MiB, fuel 100 G). The designs make **no licence claim**; the
licence is pending. Sample response bodies (`{"words": 1834}`, a reading list) are illustrative.

## Next

Pick a direction (or a mix, e.g. A's mark with C's plane colours for diagrams). The chosen one then
gets: production SVG assets (mark, wordmark, favicon), light and dark token sets, and the
restact.org build in the `restact-site` repo.
