# Core database (provenance)

`LambdaCore.db` is the canonical LambdaMOO **LambdaCore** core database, used by
`moo-demo/tools/import-core.mjs` to seed the REST/ACT `world` object. It is **not**
committed (see `moo-demo/.gitignore`); fetch it with `moo-demo/scripts/fetch-core.sh`.

- **File:** `LambdaCore.db`
- **Format:** `** LambdaMOO Database, Format Version 4 **`
- **Size:** 2,314,940 bytes
- **sha256:** `e453a0d4f837db9969e2fa00250c3a58aafcf0d843d96495c1dd81924ebf4747`
- **Source:** https://raw.githubusercontent.com/SevenEcks/LambdaMOO/master/LambdaCore-latest.db
  (the canonical `ftp://ftp.lambda.moo.mud.org/pub/MOO/LambdaCore-latest.db` was unreachable;
  this GitHub mirror carries the same LambdaCore snapshot.)
- **Fetched:** 2026-06-04

Fallback if the mirror disappears: LambdaMOO's tiny `Minimal.db`
(`https://raw.githubusercontent.com/toddsundsted/lambdamoo/master/Minimal.db`,
Format Version 1, ~321 bytes — #0 system / #1 root / #2 wizard / #3 first room).
