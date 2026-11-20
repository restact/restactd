# Facilitator: fix-the-fact items for the ADR (applied in Phase 5 alongside adopted amendments)

- **D11 "The `Location` sent"** (T4a review C1, 11-10):
  - **What's wrong:** sending the url crate's serialization turns `/.//evil.example/x` into `//evil.example/x`, a network-path reference and so an open redirect.
  - **Add:** "A path-form value whose serialization begins `//` is refused."
  - **For PR #90:** the vector `/.//evil.example/` | any grant | refused, plus a sentence on which bytes the server sends.
- **Research A:** GitHub keeps `X-GitHub-Delivery` the same on redelivery, which contradicts draft :994. A draft-gap item.
- **Research B6:** migration numbers 0015 to 0017 are claimed by open branches, so the first free number is 0018. Plan T17 must take the next free number at dispatch.
