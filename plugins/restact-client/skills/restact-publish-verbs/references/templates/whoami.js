// whoami — a FUNCTION (invoked with GET): reports the caller back to itself.
//
// `caller` is the ambient caller-identity capability: a read-only
// view of whoever invoked this verb — the *same* principal the host uses for
// authorization and run-as-caller. It needs no grant (like `log`) because it
// reveals no authority the caller doesn't already hold over themselves. Use it
// to personalize a response, write an audit trail, or key per-user data.
//
//   caller.subject()      -> an opaque per-owner id (pairwise by default), or null when anonymous
//   caller.subjectKind()  -> "pairwise" or "real"
//   caller.isAnonymous()  -> true when unauthenticated
//   caller.roles()        -> array of roles   (from the token / identity)
//   caller.scopes()       -> array of scopes
//   caller.claim(name)    -> a scalar token claim, or null unless the operator lists it
//   obj.setSubject(name)  -> store the caller's REAL subject in a property (ADR-0173)
//
// On a host with no auth configured every caller is anonymous — send a bearer
// token (or sit behind a trusted identity proxy) and the fields fill in.
function invoke(input) {
  return JSON.stringify({
    // `?? null` keeps the key in the JSON: an anonymous subject is `undefined`,
    // which JSON.stringify would otherwise drop.
    subject: caller.subject() ?? null,
    kind: caller.subjectKind(),
    anonymous: caller.isAnonymous(),
    roles: caller.roles(),
    scopes: caller.scopes(),
  });
}
