# Contributing

Bug reports, fixes, examples and documentation changes are welcome. The full guide is
[docs/project/contributing.md](docs/project/contributing.md): how to set up, the branch and pull
request flow, the tests a change must pass, and the compatibility rules.

In short:

- Open an issue before a large change, and describe the problem before the solution.
- Keep a pull request to one concern, with its tests and docs. Name the issue it touches
  (`Closes #N` or `Part of #N`).
- Run `make ci`, plus the black-box suites for what you changed, before you ask for review.
- Report security problems privately, as [SECURITY.md](SECURITY.md) describes, not in an issue.

By contributing you agree to the project's [code of conduct](CODE_OF_CONDUCT.md).

## Comments

Say why the code can't show, in a line or two, and link the ADR when it holds the reasoning. Leave
out history ("previously", "before this change") and internal stage, round or review-finding
labels. Keep the reason a security check exists, shortened, never dropped. Give each manifest
dependency at most one comment line. The full rules are in
[docs/project/contributing.md](docs/project/contributing.md#comments).

## Licence and sign-off

restactd is licensed under the [Apache License, Version 2.0](LICENSE), and a contribution is
licensed under the same terms (section 5 of the licence).

Every commit must carry a `Signed-off-by:` line with your name and email, certifying the
[Developer Certificate of Origin 1.1](https://developercertificate.org/): that you wrote the
change, or otherwise have the right to submit it under the project's licence. `git commit -s` adds
the line. To sign off the commits already on your branch, run
`git rebase --signoff $(git merge-base HEAD upstream/main)` (where `upstream` is this repository)
and force-push the branch.

A check on each pull request verifies that every commit, merge commits aside, carries a
`Signed-off-by:` line matching its author's name and email. Dependabot's own sign-off is accepted. The check
is not required to merge. If it fails, run the `git rebase --signoff` command above and force-push.
Set `user.name` and `user.email` to the identity the commits are authored with, so the sign-off
matches.
