# whoami — a FUNCTION (invoked with GET): reports the caller back to itself.
#
# `caller` is the ambient caller-identity capability: a read-only
# view of whoever invoked this verb — the *same* principal the host uses for
# authorization and run-as-caller. It needs no grant (like `log`) because it
# reveals no authority the caller doesn't already hold over themselves. Use it
# to personalize a response, write an audit trail, or key per-user data.
#
#   caller.subject()       -> an opaque per-owner id (pairwise by default), or None when anonymous
#   caller.subject_kind()  -> "pairwise" or "real"
#   caller.is_anonymous()  -> True when unauthenticated
#   caller.roles()         -> list of roles   (from the token / identity)
#   caller.scopes()        -> list of scopes
#   caller.claim(name)     -> a scalar token claim, or None unless the operator lists it
#   obj.set_subject(name)  -> store the caller's REAL subject in a property (ADR-0173)
#
# On a host with no auth configured every caller is anonymous — send a bearer
# token (or sit behind a trusted identity proxy) and the fields fill in.
# Returning a dict sends it as JSON (the runner serializes any dict/list).
def invoke(input):
    return {
        "subject": caller.subject(),
        "kind": caller.subject_kind(),
        "anonymous": caller.is_anonymous(),
        "roles": caller.roles(),
        "scopes": caller.scopes(),
    }
