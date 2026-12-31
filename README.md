# awrap

awrap runs a coding agent as a Unix filter: a prompt goes in, and an
artifact that passed your acceptance gates comes out on stdout.

```sh
echo "Write a haiku about pipes." | awrap run --harness pi \
  --gate lines 'test "$(wc -l < "$AWRAP_CANDIDATE")" -eq 3' > haiku.txt
```

awrap drives the agent's own session through its native protocol
(`pi --mode rpc` or `agy acp`). Each time the agent ends a turn, awrap
checks the output against the gates. If a gate fails, awrap sends the gate
name, exit code and output back into the same session and the agent fixes
the problem in another turn. When every gate passes, awrap ends the session
and delivers the artifact.

## How a run works

1. awrap starts the harness in its own process group and starts a session.
2. The first prompt is your prompt plus a short note: write the artifact to
   `$AWRAP_OUT` (content mode), or edit the working tree (patch mode).
3. When a turn ends, awrap snapshots the candidate and runs every gate in
   order with `sh -c`. The candidate path is in `$AWRAP_CANDIDATE`.
4. A failing gate becomes a repair message in the same session, until
   `--max-attempts` turns have been checked.
5. On acceptance, the artifact is written to stdout or atomically to `--out`.

stdout carries only the accepted artifact. On any other outcome stdout stays
empty and an existing `--out` file is left untouched. Progress goes to
stderr as short single lines, which read well in CI logs:

```text
awrap: started harness `pi` (pid 4242)
[pi] session 0f3c…, model provider/model
[tool] bash cargo test
[text] The tests pass now. I wrote the summary to $AWRAP_OUT.
awrap: checking attempt 1
awrap: running gate `lint`
awrap: attempt 1: gate `lint` failed with exit code 1
awrap: sending gate feedback to the agent
awrap: attempt 2: all gates passed
awrap: run 9a1b2c3d4e5f finished: accepted (exit 0)
```

The raw protocol stream is written only when you ask for it with
`--events <path>`.

## Harnesses

| Harness | What runs | Session | Repair turns | Mid-turn steer |
|---|---|---|---|---|
| `pi` | `pi --mode rpc --no-approve --no-extensions` | kept; id and file in the trace | yes | yes |
| `agy` | `agy acp --stdio --dangerously-skip-permissions` | kept; id in the trace | yes | no |
| `cmd` | any command (`--harness-cmd ...`), prompt on stdin | none | no | no |
| `fixture` | a shell script speaking the pi RPC protocol | scripted | yes | yes |

- `pi`: `--model`, `--effort` (as `--thinking`) and `--session-dir` are
  passed through. awrap reads `sessionId` and `sessionFile` with
  `get_state`, and a turn ends at `agent_settled`.
- `agy`: awrap waits for each handshake response before the next request
  (`initialize`, `session/new`, then `session/set_config_option` for
  `model` and `thought_level`). A turn ends with the `session/prompt`
  response. Permission requests are granted with the first allow option.
- `cmd`: the command's exit ends its only turn; a failed gate ends the run.
- `AWRAP_PI_BIN` and `AWRAP_AGY_BIN` override the executables.

## Modes

**content** (default). The agent writes the artifact to the file named by
`$AWRAP_OUT`. Gates check a snapshot copy, so later writes cannot change
what was checked. A turn that leaves no file counts as an attempt and the
agent is told the file is missing.

**patch**. The artifact is a binary-safe `git diff` against the commit the
run started from.

- `--isolate worktree` (default): the agent works in a temporary detached
  worktree, so your checkout stays untouched. Commits the agent makes are
  part of the patch.
- `--isolate none`: the agent edits your working tree in place. awrap
  snapshots the starting state with a private index, so the patch holds
  only the agent's changes and your `.git/index` is never written.

Each candidate patch is applied to a fresh verify worktree and the gates run
there. A turn with no changes counts as an attempt.

## Options

```text
awrap run [OPTIONS]
  --prompt <TEXT>           prompt text
  --prompt-file <PATH|->    prompt file, `-` for stdin
  --harness <HARNESS>       fixture | pi | agy | cmd
  --fixture-script <PATH>   fixture script (or AWRAP_FIXTURE_SCRIPT)
  --harness-cmd <CMD>...    cmd harness command line (consumes the rest)
  --model <MODEL>
  --effort <EFFORT>         off | minimal | low | medium | high | xhigh | max
  --mode <MODE>             content (default) | patch
  --isolate <ISOLATE>       patch mode: worktree (default) | none
  --gate <NAME> <CMD>       acceptance gate, repeatable, run in order
  --gate-timeout <DUR>      per gate (default 60s)
  --soft-timeout <DUR>      steer the agent to wrap up after this long
  --hard-timeout <DUR>      kill everything after this long (default 1h)
  --max-attempts <N>        checked turns (default 3)
  --skip-unless <CMD>       skip the run (exit 0, no output) unless CMD succeeds
  --out <PATH|->            output file, atomic; `-` or omitted for stdout
  --trace <PATH>            JSON trace of the run
  --events <PATH>           raw harness event stream (JSON lines)
  --session-dir <PATH>      native session directory (pi)
  --work-dir <PATH>         temporary run state (default <repo>/.tmp)
  --kill-grace <DUR>        SIGTERM to SIGKILL grace (default 3s)
```

Durations accept `ms`, `s`, `m`, `h`, or a bare number of seconds.

The prompt comes from `--prompt`, from `--prompt-file`, or, when neither is
given and stdin is not a terminal, from stdin. A blank prompt is an error.

`--gate` always takes two arguments, a name and a shell command, so
commands such as `CI=true make lint` stay whole:

```sh
awrap run --harness agy --prompt-file task.md \
  --gate json 'jq -e . "$AWRAP_CANDIDATE"' \
  --gate schema 'CI=true ./check-schema "$AWRAP_CANDIDATE"' \
  --out result.json --trace trace.json
```

## Budgets

- `--soft-timeout`: when it passes during a turn, awrap steers the running
  turn (`pi` and `fixture`) with a `[SOFT BUDGET]` message asking the agent
  to finish. Repair messages carry `[SOFT BUDGET]` after the soft timeout
  and when only one attempt is left.
- `--hard-timeout`: the harness process group is killed, then any orphaned
  descendants (Linux makes awrap their reaper), and awrap exits 124.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | accepted, or skipped by `--skip-unless` |
| 1 | execution, protocol or I/O error |
| 2 | invalid command line |
| 3 | attempts exhausted after at least one candidate was checked |
| 4 | no candidate: the agent never produced output or changes, or the harness died |
| 124 | hard timeout |
| 129, 130, 143 | SIGHUP, SIGINT, SIGTERM |

## Trace

`--trace` writes a JSON record on every outcome: run id, harness, model,
mode, duration, `stop_cause`, `exit_code`, `soft_budget_reached`,
`soft_steer_sent`, `session_id`, `session_file`, the harness exit code, and
every attempt with its gate results (exit code, timeout, truncated output).

## Building

```sh
mise run fmt
mise run clippy
mise run test
mise run build
```

## License

MIT
