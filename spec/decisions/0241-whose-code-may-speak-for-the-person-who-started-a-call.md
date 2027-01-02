---
status: accepted
amends: [84]
summary: >-
  identity.invoker() answers only if every verb on the way belongs to the person the call is for, to the owner of the
  verb it calls, or to an account in that verb's invokerVia, and runs code its owner saved. Below any other verb the
  read ends the verb with 403, also where that verb runs as its caller. Same token, no new setting.
---
# ADR-0241: Whose code may speak for the person who started a call (restactd#2661)

**Status.** Accepted. · **Amends:** ADR-0084 · **Feature token:** none of its own, the rule is part of `identity-invoker` ·
**Driven by:** restactd#2661 · **Relates to:** ADR-0044, ADR-0060, ADR-0109, ADR-0187, ADR-0190, ADR-0193, ADR-0196,
ADR-0197, ADR-0203, ADR-0223, ADR-0227. The core draft ("Caller Identity"), the row `identity-invoker` of the feature
registry and the comment of `invoker` in `wit/identity.wit` change with it. No signature, no x-restact schema and no
stored-format change.

## Context

Olive's action `profiles:publish` makes a person's profile public. It runs as its owner, because the directory is
Olive's, and it asks `invoker()` whose profile that is. Mallory deploys a game. Bob plays it. The game runs as Bob, as
every verb does by default, and composes `profiles:publish`. Judged by the principal alone, the chain is Bob's from end to
end, so `invoker()` says Bob and the profile is public. Bob never asked for that, and Olive's verb cannot see that
somebody else's code did.

The principal of a calling frame says whose rights it has. It does not say whose code chose the call, and that is what a
verb relies on when it does something because a person asked. Below another owner's `runs_as=owner` verb the two are the
same account. Below a verb that runs as its caller they are not.

## Decisions

**D1. Both the principal and the owner of the calling verb are judged.** At every call from the root down to the frame
that asks, the principal the calling frame runs as and the owner of the calling verb each have to be the originator, the
owner of the verb it calls, or an account that the policy of the verb it calls lists in `invokerVia`. As in ADR-0084, the
anonymous owner of a called verb does not count, the root frame may always ask, and a later step cannot repair an earlier
one.

**D2. An owner counts only for code it saved.** The current code of the calling verb has to be saved by its owner with a
full-authority credential, the fact ADR-0196 D3 records. Where the originator owns the calling verb, a save by an agent
under a delegation they gave counts too, as it does in ADR-0227 D2. Code saved by somebody with a `write` grant, and code
of a verb an operator moved to a new owner, is nobody's until the owner saves it again.

**D3. Seeded and native verbs.** A verb that `anonymous` owns and no named principal has saved is the code of
`anonymous`. It passes the name on when the originator is anonymous, and otherwise only where `invokerVia` lists
`sub:anonymous`. Seeds are such verbs, and so is whatever was deployed while the host ran without authentication; the
record cannot tell them apart (ADR-0227 D3). A seed never asks itself, as it cannot have the grant (ADR-0193). A native
verb is host code and is judged by the principal it runs as alone.

**D4. Where it is decided.** In the function both executors run for every composed call, before the called verb switches to
its owner. It compares what the frame already holds: the owner, and who saved the code that is running. It reads no store
and costs the same few comparisons under process isolation, where the worker takes these facts from the records it loads
itself. Nothing a verb sends takes part, and the facts are those of the code that runs, also when the verb is replaced
meanwhile.

**D5. The answer.** As in ADR-0084: the read ends the verb with `403` `forbidden`, and the verb cannot catch it. The
detail is the sentence of ADR-0084 where an account is not allowed. Where the account is allowed and the code is not its
own it is "this verb may not ask who started this call, because a verb on the way here runs code that its owner did not
save with their own credential; this lasts until that owner saves the code again". The first step that fails decides.

**D6. A verb that must not be driven by other people's code asks first.** An action that runs as its owner, and does
something a person has to have asked for, is deployed with `invoker=1` and calls `invoker()` before anything else, even if
it has no use for the name. A verb that does not ask may be composed by every verb whose caller its `execute` list admits.

**D7. What the answer does not say.** It says that no other account's code is between the person and the verb. It does not
say that the person meant it. A page that holds their token, an agent that read a hostile text, and a link that leads to a
function all send the request the person would send.

## What an attacker gains

- **Who controls a verb that others run:** less than without the rule. It still has its caller's rights for everything that
  does not ask, and can still be bounded by the caller (ADR-0187, ADR-0190) and the operator (ADR-0227). It can make its
  own call fail.
- **Who may write somebody else's verb:** nothing. Their save takes the verb out of the chain.
- **Who controls an agent of the person:** a call in the person's name from code the agent saved in a verb the person owns,
  once the person runs that verb. The person gave it that place.
- **Who controls an object's value or a request:** nothing. Neither is looked at.
- **Who owns a composing verb and reads the refusal:** that a verb on the way is not allowed or not saved by its owner. No
  name and no route.

## Alternatives considered

- **A word for the owner to set at the deploy, such as `callers=` with routes, or a value for "no calling verb".** It is a
  second list beside `execute`, a redeploy that forgets it opens the verb, and the gap stays for every author who has not
  heard of it.
- **A function that says whether a verb made the call, or which one.** It changes the verb interface, and `invoker()` keeps
  answering for those who do not call it. A person's own helper and the owner's own front would count as "not direct" and
  have to be told apart by hand.
- **Refusing the call and not the read.** Every shared service that runs as its owner and has no use for the name would
  need a list of its callers.
- **No verb that runs as its owner may be composed by another owner's, unless it says so.** The same, for more verbs.
- **Judging only the verb that made the last call.** A relay of the verb's own owner in between would hide the one above it.
- **Only the immediate caller's account, in place of the originator.** ADR-0084 rule 1 answers it.
- **Counting code an agent saved for every owner.** An agent with leave to deploy in one place could then drive, through
  the owner's own verbs, actions its grant does not reach.
- **A value of `invokerVia` for every account.** An audit log that takes entries from everybody's verbs would use it. It is
  the case this record closes, it can be added later, and until it is, the missing entry is a visible `403`.
- **Documentation alone.** The mistake gives access and shows nobody an error.

## Consequences

- An application whose verbs belong to one account needs no change, and neither does a person who composes somebody's
  action from a verb of their own.
- Verbs of different accounts that compose each other and ask for the name need an entry in `invokerVia`, which covers
  every verb of the account, whoever it runs as.
- A shared verb that an agent deployed for its owner stops the name until the owner saves it with their own credential.
- `subject()` is not covered. In a verb that runs as its caller it names the caller whoever composed it. Such a verb has
  only the caller's rights, unless a list admits it by its author (ADR-0223); one that speaks for a person there asks
  `invoker()`.

## Channel reach (consumer ADR-0052)

The HTTP API, `/mcp` and `restact mcp` get the rule from the host: each of their calls starts a tree, and the verb it names
may ask. The text of the bridge's policy tool and the sheets of `plugins/` on `invokerVia` change. Discovery,
`:verb/access` and the deployment tag do not.

## Residual risk

- D7: a request a person did not intend looks like one they did. An action that cannot be undone asks for a confirmation the
  caller's own client shows.
- A verb of the owner's that composes a route it is given carries a stranger's choice. Its `calls` list bounds which.
- An account in `invokerVia` is trusted with everything it deploys later.

## References

- restactd#2661
- ADR-0084 (`invoker()` and `invokerVia`), ADR-0196 (who saved the code), ADR-0227 (the same two tiers for a caller's own
  code), ADR-0203 (the relay an operator of the bridge had to stop)
