// fixture: the token appears only inside a comment. The guard is textual (a grep, not a parser),
// so this must still be a violation — commenting out a call site does not make the string vanish
// from the source, and a reviewer skimming diffs should still see it flagged.
// el.innerHTML = "this is commented out but the guard must still catch the token";
export const noop = true;
