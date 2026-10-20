# Contributing

## Repository rules

1. **English only.** Every file in this repository, including commit messages,
   comments, docs, and CLI output, is written in English.
2. **No em-dash.** The character U+2014 is rejected in paths, file content, and
   commit messages. Use a colon, comma, parentheses, or a plain hyphen instead.
3. **No Co-authored-by trailers.** Bots and AI assistants must not be credited as
   co-authors. The commit-msg hook rejects the trailer entirely.
4. **Scratch space.** Anything that is not part of the documented project layout
   goes in `.void/`, which is git-ignored. Do not add ad-hoc directories to the
   repository root.
5. **Measure performance.** A change that affects the render loop must keep the
   idle and CPU budgets in the performance budget section of the design notes
   intact, or update the budget with evidence.

## Setup

Enable the tracked hooks once per clone:

```bash
git config core.hooksPath .githooks
```

The hooks are:

| Hook | Enforces |
|---|---|
| `pre-commit` | no U+2014 in paths or staged content |
| `commit-msg` | no U+2014 and no Co-authored-by trailer in messages |

CI repeats the same checks, so a bypassed hook still fails the build.

## Build and test

```bash
nix develop
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
```

## Commit style

Use the imperative mood, for example `add layer-shell output tracking`. Keep the
subject under 72 characters. Explain the why in the body, not the what.
