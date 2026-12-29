# Contributing

Bug reports, fixes, examples and documentation changes are welcome. See
[docs/project/contributing.md](docs/project/contributing.md) for setup instructions, the branch
and pull request workflow, required tests and compatibility rules.

- Open an issue before a large change, and describe the problem before the solution.
- Keep a pull request to one concern, with its tests and docs. Name the issue it touches
  (`Closes #N` or `Part of #N`).
- Run `make ci`, plus the black-box suites for what you changed, before you ask for review.
- Report security problems privately through the channel in [SECURITY.md](SECURITY.md). Keep the details out of public issues.

By contributing you agree to the project's [code of conduct](CODE_OF_CONDUCT.md).

## Comments

Use a line or two to explain decisions the code alone can't show. Link the ADR if it explains
the decision. Leave out history ("previously", "before this change") and internal stage, round
or review labels. When shortening a comment, keep the reason for any security check. Limit each
manifest dependency to one comment line. See the full rules in
[docs/project/contributing.md](docs/project/contributing.md#comments).

## Licence and sign-off

restactd is licensed under the [Apache License, Version 2.0](LICENSE), and a contribution is
licensed under the same terms (section 5 of the licence).

Add a `Signed-off-by:` line with your name and email to every commit. Under the
[Developer Certificate of Origin 1.1](https://developercertificate.org/), your sign-off certifies
that you wrote the change or otherwise have the right to submit it under the project's licence.
Use `git commit -s` to add the line when you commit.

To sign off the commits already on your branch, run
`git rebase --signoff $(git merge-base HEAD upstream/main)` (where `upstream` is this repository)
and force-push the branch.

The pull request check looks for a `Signed-off-by:` line that matches each commit author's name
and email. It skips merge commits and accepts Dependabot's own sign-off. A failing check does
not block merging. Before using `git rebase --signoff` to fix a failure, make sure `user.name`
and `user.email` match the author identity on your commits.
