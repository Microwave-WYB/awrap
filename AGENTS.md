# Contributor guide

## Layout

- `src/main.rs` is a thin entry point; everything else lives in the library
  (`src/lib.rs`) so it can be tested directly.
- Use the file-per-module layout: a module `foo` with children is
  `src/foo.rs` plus `src/foo/*.rs`. Do not use `mod.rs` files.
- `src/state.rs` holds the run state machine. `transition(state, event)`
  is pure and returns effects as data; `src/runner.rs` executes them from a
  single event loop, with one task per resource (harness stdin, harness
  stdout, each gate check) talking to it over channels.
- `src/harness.rs` and `src/harness/*.rs` hold the drivers. A driver is a
  `LaunchPlan` (plain data: argv, environment) plus a codec that turns
  protocol lines into `Output` values without doing I/O, so both can be
  unit tested.
- `src/delivery.rs` holds atomic writes, git worktree and patch handling,
  and the trace.

## Code style

- Rust 2024 edition, formatted with `cargo fmt`, clippy clean with
  `-D warnings`.
- Model configuration and run states with types that make illegal
  combinations unrepresentable; validate input once, at the edge.
- Return errors instead of panicking. Runtime code does not use `unwrap` or
  `expect` (tests may).
- `unsafe` is limited to two audited calls in `src/process.rs`: the
  `killpg` wrapper and the Linux `prctl(PR_SET_CHILD_SUBREAPER)` call.
- Children run in their own process group. stdout carries only the
  accepted artifact; progress goes to stderr as short single lines.
- Keep dependencies few and light.

## Checks

```sh
mise run fmt
mise run clippy
mise run test
```

Integration tests in `tests/e2e.rs` run the real binary against scripted
harnesses: fixture scripts that speak the pi RPC protocol, a mock `agy`
ACP server, and plain commands. Test scratch files go under `<repo>/.tmp/`,
which is ignored by git.
