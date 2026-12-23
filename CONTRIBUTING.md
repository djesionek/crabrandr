# Contributing to crabrandr

Read [AGENTS.md](AGENTS.md) first. It holds the project rules, and this file does not repeat them.
The specification is [docs/SPEC.md](docs/SPEC.md), the milestones are in
[docs/ROADMAP.md](docs/ROADMAP.md), and the issue plan is in
[docs/IMPLEMENTATION.md](docs/IMPLEMENTATION.md).

## Workflow

- One issue, one branch, one pull request. Work only on issues whose dependencies are closed
  (see IMPLEMENTATION §3).
- The PR title starts with the plan ID, if the issue has one, for example `M1-07: …`.
- The PR description follows the template: requirement IDs, "Done when" evidence, and test
  output. It closes the issue with `Closes #n`.
- Review is done by someone other than the author.

## Issues

- Use the task, bug or decision template. Decision issues are answered by the maintainer;
  they are closed by a change to the spec, not by a comment.

## Licence

crabrandr is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option. By contributing, you agree that your contribution is licensed under the same terms.

Do not copy code from ARandR or autorandr. Both are GPL-3 and incompatible with this project.
Implement from documented behaviour only (the xrandr man page, the RandR protocol, the i3 IPC
documentation).
