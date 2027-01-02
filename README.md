# awrap

**Turn coding agents into gated build steps for Make, mise, and CI.**

A prompt goes in, awrap drives the agent through its native session protocol,
runs your acceptance gates after each turn, feeds failures back into the same
session for repair, and writes the accepted artifact to stdout or atomically
to `--out`.

```text
prompt ──► agent turn ──► snapshot & gates ──► pass? ──► stdout / --out
               ▲                 │
               └── gate output ◄─┘ (fail, retries left)
```

```makefile
docs/api-summary.md: $(wildcard src/*.rs) prompts/api-summary.md
	awrap run --harness pi --prompt-file prompts/api-summary.md \
	  --gate nonempty 'test -s "$$AWRAP_CANDIDATE"' \
	  --gate heading 'head -n 1 "$$AWRAP_CANDIDATE" | grep -q "^# "' \
	  --out $@ -- --no-approve --no-extensions --no-mcp
```

stdout carries only the accepted artifact. On any other outcome stdout stays
empty and an existing `--out` file is left untouched. Progress goes to
stderr as short single lines suitable for CI logs:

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

The raw protocol stream is written only when you pass `--events <path>`.

## Harnesses

| Harness | Default command | Session | Repair turns | Mid-turn steer |
|---|---|---|---|---|
| `pi` | `pi --mode rpc [EXTRA_ARGS...]` | kept; id and file in the trace | yes | yes |
| `codex` | `codex app-server [EXTRA_ARGS...]` | kept; id and file in the trace | yes | yes |
| `agy` | `agy acp --stdio --dangerously-skip-permissions [EXTRA_ARGS...]` | kept; id in the trace | yes | no |
| `acp` | `<CMD...>` after `--` (any ACP stdio agent) | kept; id in the trace | yes | no |
| `cmd` | `<CMD...>` after `--`, prompt on stdin | none | no | no |
| `fixture` | `sh <script>` speaking pi RPC | scripted | yes | yes |

- `pi`: `--model`, `--effort` (as `--thinking`, all 7 values) and
  `--session-dir` are passed through. awrap passes only `--mode rpc` by
  default; pass extra flags after `--` (for clean CI runs, use
  `-- --no-approve --no-extensions --no-mcp`). awrap reads `sessionId` and
  `sessionFile` with `get_state`, and a turn ends at `agent_settled`.
- `codex`: runs `codex app-server` over stdio JSON-RPC (`initialize`,
  `initialized`, `thread/start`, `turn/start`). Sets `approvalPolicy: "never"`
  and `sandbox: "danger-full-access"` (with `sandboxPolicy: {"type": "dangerFullAccess"}`
  on each turn), matching `pi` and `agy`; use an outer container or `bwrap`
  wrapper when you need filesystem or network isolation.
  `thread/start.params.config` carries `model_reasoning_effort` (when
  `--effort` is set) and `mcp_servers` (when `--mcp-config` is set). The
  `codex` schema accepts any non-empty `reasoning_effort` string; current
  `codex 0.180.0` models advertise `low|medium|high|xhigh|max` (some also
  advertise `ultra` and `persistent`). `--session-dir` is rejected with exit 2.
  Soft timeouts send `turn/steer` (race errors are logged and ignored);
  shutdown sends `turn/interrupt` if a turn is active.
- `agy`: built-in ACP preset. `--effort` accepts `low|medium|high|xhigh`
  (`off|minimal|max` are rejected with exit 2; `xhigh` availability depends
  on the selected model).
- `acp`: runs any Agent Client Protocol stdio agent after `--` (for example
  `claude-agent-acp`, `codex-acp`, `gemini --acp`, `opencode acp`). awrap
  waits for each handshake response in order (`initialize`, `session/new`,
  then optional `session/set_config_option` calls for `model` and
  `thought_level`). Permission requests pick the first allow option, or
  reply `cancelled` when none is offered.
- `cmd`: runs any command after `--`. Its exit ends the only turn; a failed
  gate ends the run. `--events` produces an empty file with `cmd` because
  stdout is forwarded to stderr instead of parsed as protocol frames.
- `AWRAP_PI_BIN`, `AWRAP_CODEX_BIN`, and `AWRAP_AGY_BIN` override the built-in executables.

## Modes

**content** (default). The agent writes the artifact to the file named by
`$AWRAP_OUT`. Gates check a snapshot copy, so later writes cannot change
what was checked. A turn that leaves no file counts as an attempt and the
agent is told the file is missing.

**patch**. The artifact is a binary-safe `git diff` pinned against user git
configuration (`--no-textconv --src-prefix=a/ --dst-prefix=b/ --no-relative
--submodule=short`).

- `--isolate worktree` (default): the agent works in a temporary detached
  worktree based on the starting commit, so your checkout stays untouched.
  Commits the agent makes stay in the patch. Verify worktrees also check
  out the starting commit as `HEAD`, so `git diff HEAD` inside gates
  matches the patch base.
- `--isolate none`: the agent edits your working tree in place. awrap
  snapshots the starting working tree (including uncommitted changes) with
  a private index, so the patch holds only changes made after that
  snapshot. awrap never writes your `.git/index` (commands the agent runs
  itself, such as `git add` or `git commit`, still touch it). Paths under
  the repository for temporary run state, `--events`, and `--session-dir`
  are excluded from the snapshot and patch.

Each candidate patch is applied to a fresh verify worktree and the gates run
there. Verify worktrees do not include submodules or ignored build caches,
so builds inside gates start cold. A turn with no changes counts as an
attempt.

## MCP Injection

`--mcp-config <FILE>` accepts standard MCP server JSON:

```json
{
  "mcpServers": {
    "fs": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
    "docs": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ${DOCS_TOKEN}" } }
  }
}
```

When `--mcp-config` is omitted, awrap creates no temporary directory and
passes no MCP configuration. When provided:

- `codex`: passed directly via `thread/start.params.config.mcp_servers` (no
  temporary directory; stdio entries keep `command`/`args`/`env`/`cwd`, http
  entries map `headers` to `http_headers`, and every entry sets
  `"tool_timeout_sec": max(hard_timeout, 60)`).
- `agy` / `acp`: converted to ACP `session/new.params.mcpServers` (both
  stdio and http entries).
- `pi`: creates a temporary `--agent-dir` under `<run_dir>/pi-agent`,
  symlinks `auth.json` and `models.json` from `$PI_CODING_AGENT_DIR` (or
  `~/.pi/agent`) if present without copying `settings.json`, writes
  `mcp.json` with `"exposure": "direct"` and
  `"timeout": max(hard_timeout, 60)`, and removes the directory on exit.
- `cmd`: rejected with exit 2.
- `fixture`: passed as `AWRAP_MCP_CONFIG` for testing.

## Options

```text
awrap run [OPTIONS] [-- <EXTRA_ARGS...>]
  --prompt <TEXT>           prompt text
  --prompt-file <PATH|->    prompt file, `-` for stdin
  --harness <HARNESS>       fixture | pi | codex | agy | acp | cmd
  --fixture-script <PATH>   fixture script (or AWRAP_FIXTURE_SCRIPT)
  --model <MODEL>           model id (not cmd or fixture)
  --effort <EFFORT>         off | minimal | low | medium | high | xhigh | max
                            (agy accepts low | medium | high | xhigh)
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
  --session-dir <PATH>      native session directory (pi only)
  --mcp-config <PATH>       optional MCP servers JSON file
  --work-dir <PATH>         temporary run state (default <repo>/.tmp, else
                            $XDG_RUNTIME_DIR/awrap if 0700, else ./.tmp)
  --kill-grace <DUR>        SIGTERM to SIGKILL grace (default 3s)
  -- <EXTRA_ARGS...>        appended to pi/codex/agy, or full command for acp/cmd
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

awrap run --harness codex --effort low --prompt-file task.md \
  --gate json 'jq -e . "$AWRAP_CANDIDATE"' \
  --out result.json --trace trace.json
```

See [examples/](examples/) for `Makefile`, `mise.toml`, `bwrap.sh`,
`docker-content.sh`, `docker-patch.sh`, and `github-actions.yml`.

## Budgets

- `--soft-timeout`: when it passes during a turn, awrap steers the running
  turn (`pi`, `codex`, and `fixture`) with a `[SOFT BUDGET]` message asking the agent
  to finish. Repair messages carry `[SOFT BUDGET]` after the soft timeout
  and when only one attempt is left.
- `--hard-timeout`: measured from the start of the run (covering
  `--skip-unless` and the turn loop). On timeout the harness process group
  is killed, orphaned descendants are reaped (Linux subreaper), and awrap
  exits 124.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | accepted, or skipped by `--skip-unless` |
| 1 | execution, protocol, turn error without candidate, or I/O error |
| 2 | invalid command line |
| 3 | attempts exhausted after at least one candidate was checked |
| 4 | no candidate: the agent never produced output or changes, or the harness died |
| 124 | hard timeout |
| 129, 130, 143 | SIGHUP, SIGINT, SIGTERM |

## Trace

`--trace` writes a JSON record on every outcome: run id, harness, model,
mode, duration, `stop_cause`, `exit_code`, `soft_budget_reached`,
`soft_steer_sent`, `session_id`, `session_file`, `harness_exit_code`, and
every attempt with `result`, optional `turn_error`, optional `message`, and
gate results (exit code, timeout, truncated output).

## Building

```sh
mise run fmt
mise run clippy
mise run test
mise run build
```

## License

MIT
