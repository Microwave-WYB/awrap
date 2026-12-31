# awrap

awrap runs a coding agent as a Unix filter. You give it a prompt and a set of
acceptance gates; it starts the agent, lets the agent submit candidates, runs
the gates on each one, and prints the first accepted artifact to stdout. Logs
go to stderr. The exit code says what happened.

```sh
awrap run --harness pi --model provider/model \
  --gate 'schema=jq -e ".items | length > 0" "$AWRAP_CANDIDATE"' \
  --prompt-file task.md > result.json
```

This makes an agent usable from `make`, shell pipelines and CI: stdout holds
only the accepted artifact, and a run that did not produce one never exits 0.

## Scope

awrap is one binary with no daemon. It does not provide sandboxes,
containers, network proxies, GPU scheduling, artifact storage or workflow
DAGs. Run it inside whatever isolation you already use.

## Install

```sh
cargo install --git https://github.com/Microwave-WYB/awrap
```

To build from a checkout, use the tasks in `mise.toml`:

```sh
mise run build   # release binary in target/release/awrap
mise run test
```

## How a run works

1. If `--skip-unless <cmd>` is set and the command fails, awrap exits 0
   without output and does not start the agent.
2. awrap creates a private run directory (default `<repo>/.tmp/awrap-<id>`),
   a Unix socket with mode 0600, and a random 128-bit token.
3. It starts the harness in its own process group. The agent's stdout and
   stderr are both forwarded to awrap's stderr.
4. The agent submits through the `submit` MCP tool or the `awrap submit`
   command. awrap stores the candidate and runs every gate in order with
   `sh -c`, setting `AWRAP_CANDIDATE` to the candidate path.
5. A failing gate is reported back to the agent with its name, exit code,
   output (truncated to 8 KiB) and the attempts left. Once the soft budget is
   used up (past `--soft-timeout`, or at most one attempt left), replies end
   with a `[SOFT BUDGET]` notice asking the agent to wrap up.
6. When every gate passes, the agent gets a short grace period to exit, then
   its process group is terminated (SIGTERM, then SIGKILL) and the artifact is
   delivered.

## Modes

- `--mode content` (default): the agent submits the artifact itself, as text
  (`awrap submit --content`, `--stdin`) or a file (`awrap submit --file`).
- `--mode patch`: the agent edits a git working tree and calls `awrap submit`
  with no content. The artifact is `git diff HEAD --binary`, new untracked
  files included. With `--isolate worktree` (default) the agent works in a
  temporary detached worktree that is removed afterwards, so your checkout
  stays clean. `--isolate none` edits the current tree in place.

## Harnesses

| Name      | Started as | Submits via |
|-----------|------------|-------------|
| `pi`      | `pi -p --mode json --no-session --no-approve --agent-dir <tmp> ...`, prompt on stdin | MCP (`mcp.json` in a throwaway agent dir) or `awrap submit` |
| `agy`     | `agy --dangerously-skip-permissions --print <prompt> --output-format stream-json --no-server` | `awrap submit` |
| `cmd`     | `--harness-cmd <argv...>`, prompt on stdin | `awrap submit` |
| `fixture` | `sh <script>` | either; used for deterministic tests |

For `pi`, awrap creates an agent directory inside the run directory. It
symlinks `auth.json` and `models.json` from `$PI_CODING_AGENT_DIR` (or
`~/.pi/agent`), copies `settings.json`, and writes an `mcp.json` holding only
the awrap server. Your own agent directory is never modified. Extensions
installed in your agent directory are not loaded.

For `agy`, awrap leaves your MCP configuration alone and prepends submission
instructions to the prompt. The prompt is passed as one argument and is
limited to 120 KiB.

Every harness gets these environment variables: `AWRAP_SOCKET`,
`AWRAP_TOKEN`, `AWRAP_MODE`, `AWRAP_PROMPT_FILE`, `AWRAP_MCP_CONFIG` (a
standard `mcpServers` JSON file), and `AWRAP_BIN`. The directory of the awrap
binary is prepended to `PATH`.

## Command line

```text
awrap run [OPTIONS] [--prompt <TEXT> | --prompt-file <PATH>]
  --spec <FILE>            YAML, TOML, or Markdown with YAML frontmatter
  --harness <NAME>         fixture | pi | agy | cmd
  --fixture-script <PATH>  fixture harness script (or AWRAP_FIXTURE_SCRIPT)
  --harness-cmd <CMD>...   cmd harness argv; consumes the remaining arguments
  --model <ID>
  --effort <LEVEL>         off | minimal | low | medium | high | xhigh | max
  --mode <MODE>            content (default) | patch
  --isolate <KIND>         patch mode only: worktree (default) | none
  --gate <CMD>             `cmd` or `name=cmd`; repeatable, runs in order
  --gate-timeout <DUR>     per gate, default 60s
  --soft-timeout <DUR>
  --hard-timeout <DUR>     default 1h
  --max-attempts <N>       default 3
  --skip-unless <CMD>
  --out <PATH|->           default stdout; a path is written atomically
  --trace <PATH>           JSON trace, written on success and failure
  --work-dir <PATH>        parent of the run directory
  --kill-grace <DUR>       SIGTERM to SIGKILL grace, default 3s

awrap submit [--content <TEXT> | --file <PATH> | --stdin] [--summary <TEXT>]
awrap status
```

Durations take `ms`, `s`, `m` or `h` suffixes; a bare number means seconds.
CLI flags override spec fields. A gate whose command starts with
`WORD=` is read as a named gate, so give such commands an explicit name.

## Spec files

```yaml
harness: pi
model: provider/model
effort: high
mode: content
skip_unless: "test -f input.json"
gate_timeout: 30s
budget:
  soft_timeout: 3m
  hard_timeout: 5m
  max_attempts: 4
gates:
  - name: schema
    cmd: jq -e '.items | length > 0' "$AWRAP_CANDIDATE"
    timeout: 10s
  - "lint=./scripts/lint.sh \"$AWRAP_CANDIDATE\""
output:
  path: result.json
  trace: .tmp/trace.json
prompt: |
  Summarize input.json as a JSON object with an `items` array.
```

In a Markdown spec, the body after the frontmatter is the prompt. Unknown
keys are rejected, including infrastructure keys such as `image`, `volumes`
or `network`. Relative paths are resolved against the current directory.

## Exit codes

| Code | Meaning |
|------|---------|
| 0    | A submission was accepted and delivered, or `--skip-unless` skipped the run |
| 1    | Internal or I/O error |
| 2    | Invalid arguments or spec |
| 3    | Every attempt was rejected |
| 4    | The harness exited without an accepted submission |
| 124  | Hard timeout |
| 130  | SIGINT |
| 143  | SIGTERM |

Only exit code 0 after an accepted submission writes output. In every other
case stdout stays empty and the `--out` file is neither created nor changed.

## License

MIT
