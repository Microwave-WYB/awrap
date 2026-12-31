# Contributor guide

## Layout

- `src/main.rs` is a thin entry point; everything else lives in the library
  (`src/lib.rs`) so it can be tested directly.
- Use the file-per-module layout: a module `foo` with children is
  `src/foo.rs` plus `src/foo/*.rs`. Do not use `mod.rs` files.
- `src/state.rs` holds the run state machine. `transition(state, event)`
  is pure and returns effects as data; `src/runner.rs` executes them from a
  single event loop.
- Harness adapters live in `src/harness/` and return a `LaunchPlan` (plain
  data) so argv and environment handling can be unit tested.

## Code style

- Rust 2024 edition, formatted with `cargo fmt`, clippy clean with
  `-D warnings`.
- Model configuration and run states with types that make illegal
  combinations unrepresentable; validate input once, at the edge.
- Return errors instead of panicking. Runtime code does not use `unwrap` or
  `expect` (tests may).
- `unsafe` is limited to two audited calls in `src/process.rs`: the
  `killpg` wrapper and the Linux `prctl(PR_SET_CHILD_SUBREAPER)` call.
- Children run in their own process group and their output goes to stderr;
  stdout carries only the accepted artifact.
- Keep dependencies few and light.

## Checks

```sh
mise run fmt
mise run clippy
mise run test
```

Integration tests in `tests/` run the real binary with the fixture harness.
Test scratch files go under `<repo>/.tmp/`, which is ignored by git.
