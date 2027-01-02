//! The cmd harness and the agy ACP driver (against a mock `agy`).

use std::fs;

use serde_json::Value;

use crate::support::*;

#[test]
fn cmd_harness_gets_prompt_on_stdin_and_runs_once() {
    let scratch = Scratch::new("cmd");
    let mut command = awrap_raw(&scratch);
    command.args([
        "--harness",
        "cmd",
        "--prompt",
        "Say hi.",
        "--gate",
        "nonempty",
        "test -s \"$AWRAP_CANDIDATE\"",
        "--",
        "sh",
        "-c",
        "cat > \"$FIXTURE_OUT/prompt.txt\"; echo noise; printf cmd-out > \"$AWRAP_OUT\"",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "cmd-out");
    // The command's own stdout goes to stderr.
    assert!(outcome.stderr.contains("noise"));
    let prompt = fs::read_to_string(scratch.path("prompt.txt")).unwrap();
    assert!(prompt.starts_with("Say hi.\n"), "{prompt}");
    assert!(prompt.contains("When you exit"), "{prompt}");

    // A failing gate cannot be retried: exit 3 after one attempt.
    let trace = scratch.path("trace.json");
    let mut command = awrap_raw(&scratch);
    command.args([
        "--harness",
        "cmd",
        "--prompt",
        "Say hi.",
        "--gate",
        "never",
        "false",
        "--trace",
        trace.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "printf x > \"$AWRAP_OUT\"",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(3));
    assert!(outcome.stdout.is_empty());
    let trace = read_json(&trace);
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(trace["harness_exit_code"], 0);

    // Exiting without output is exit 4.
    let mut command = awrap_raw(&scratch);
    command.args([
        "--harness",
        "cmd",
        "--prompt",
        "Say hi.",
        "--",
        "sh",
        "-c",
        "exit 5",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(4));
    assert!(outcome.stdout.is_empty());
}

/// A mock `agy acp` server. It refuses `session/new` if it arrives before
/// the `initialize` response was sent, asks for permission on every turn,
/// writes a broken artifact on turn 1 and a fixed one afterwards.
const MOCK_AGY: &str = r#"#!/bin/sh
set -u
log="$FIXTURE_OUT/acp.log"
[ "$*" = "acp --stdio --dangerously-skip-permissions" ] || { echo "bad argv: $*" >&2; exit 9; }
turn=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      early=$(timeout 0.5 sh -c 'IFS= read -r l && printf "%s" "$l"')
      if [ -n "$early" ]; then
        printf '%s\n' "$early" >> "$log"
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$id"
        exit 8
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"acp-session-1"}}\n' "$id" ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      turn=$((turn + 1))
      printf '%s\n' "$line" > "$FIXTURE_OUT/prompt-$turn.json"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working on "}}}}\n'
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"turn %s."}}}}\n' "$turn"
      printf '{"jsonrpc":"2.0","id":"perm-%s","method":"session/request_permission","params":{"sessionId":"acp-session-1","toolCall":{"toolCallId":"t%s"},"options":[{"optionId":"reject","name":"Reject","kind":"reject_once"},{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}\n' "$turn" "$turn"
      IFS= read -r reply || exit 7
      printf '%s\n' "$reply" >> "$log"
      case "$reply" in *'"optionId":"allow"'*) ;; *) exit 7 ;; esac
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"tool_call","toolCallId":"t%s","title":"Write output","kind":"edit","status":"pending","rawInput":{"path":"out"}}}}\n' "$turn"
      if [ "$turn" = 1 ]; then printf 'broken\n' > "$AWRAP_OUT"; else printf 'fixed\n' > "$AWRAP_OUT"; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
    *'"method":"session/close"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
exit 0
"#;

#[test]
fn agy_acp_handshake_repair_and_close() {
    let scratch = Scratch::new("agy");
    let agy = scratch.executable("agy", MOCK_AGY);
    let trace = scratch.path("trace.json");
    let events = scratch.path("events.jsonl");
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_AGY_BIN", &agy).args([
        "--harness",
        "agy",
        "--model",
        "test-model",
        "--effort",
        "high",
        "--prompt",
        "Write the word fixed.",
        "--gate",
        "needs-fixed",
        "grep -q fixed \"$AWRAP_CANDIDATE\" || { echo 'candidate must contain: fixed' >&2; exit 1; }",
        "--trace",
        trace.to_str().unwrap(),
        "--events",
        events.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "fixed\n");
    for expected in [
        "[agy] session acp-session-1, model test-model",
        "[text] Working on turn 1.",
        "[tool] Write output out",
        "awrap: attempt 1: gate `needs-fixed` failed with exit code 1",
        "awrap: attempt 2: all gates passed",
    ] {
        assert!(outcome.stderr.contains(expected), "missing {expected}");
    }

    let log = fs::read_to_string(scratch.path("acp.log")).unwrap();
    let steps: Vec<String> = log
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            match value["method"].as_str() {
                Some("session/set_config_option") => {
                    format!("set:{}", value["params"]["configId"].as_str().unwrap())
                }
                Some(method) => method.to_string(),
                None => "permission-reply".to_string(),
            }
        })
        .collect();
    assert_eq!(
        steps,
        [
            "initialize",
            "session/new",
            "set:model",
            "set:thought_level",
            "session/prompt",
            "permission-reply",
            "session/prompt",
            "permission-reply",
            "session/close"
        ],
        "{log}"
    );
    let repair = read_json(&scratch.path("prompt-2.json"));
    let text = repair["params"]["prompt"][0]["text"].as_str().unwrap();
    assert_eq!(repair["params"]["sessionId"], "acp-session-1");
    assert!(text.contains("Gate `needs-fixed` failed"), "{text}");
    assert!(text.contains("candidate must contain: fixed"), "{text}");

    let trace = read_json(&trace);
    assert_eq!(trace["session_id"], "acp-session-1");
    assert_eq!(trace["session_file"], Value::Null);
    assert_eq!(trace["harness"], "agy");
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(trace["soft_budget_reached"], false);
    assert!(
        fs::read_to_string(&events)
            .unwrap()
            .contains("\"sessionUpdate\":\"tool_call\"")
    );
}

#[test]
fn agy_set_config_option_error_exits_1() {
    let scratch = Scratch::new("agy-config-err");
    let mock = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s1"}}\n' "$id" ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Thinking level xhigh not offered"}}\n' "$id" ;;
  esac
done
"#;
    let agy = scratch.executable("agy", mock);
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_AGY_BIN", &agy).args([
        "--harness",
        "agy",
        "--effort",
        "xhigh",
        "--prompt",
        "hi",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(1));
    assert!(outcome.stdout.is_empty());
    assert!(
        outcome.stderr.contains("cannot set thought_level"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn pi_mcp_config_creates_and_cleans_temp_agent_dir_and_passes_extra_args() {
    let scratch = Scratch::new("pi-mcp");
    let host_agent = scratch.path("host-pi-agent");
    fs::create_dir_all(&host_agent).unwrap();
    fs::write(host_agent.join("auth.json"), r#"{"token":"ok"}"#).unwrap();
    fs::write(host_agent.join("settings.json"), r#"{"skip":true}"#).unwrap();

    let mcp_file = scratch.path("mcp.json");
    fs::write(
        &mcp_file,
        r#"{"mcpServers":{"tools":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();

    let mock_pi = r#"#!/bin/sh
set -u
printf '%s\n' "$@" > "$FIXTURE_OUT/pi-argv.txt"
prev=""
for a in "$@"; do
  if [ "$prev" = "--agent-dir" ]; then
    printf '%s' "$a" > "$FIXTURE_OUT/agent-dir.txt"
    cp "$a/mcp.json" "$FIXTURE_OUT/captured-mcp.json"
    [ -L "$a/auth.json" ] && touch "$FIXTURE_OUT/auth-linked"
    [ -e "$a/settings.json" ] && touch "$FIXTURE_OUT/settings-leaked"
  fi
  prev="$a"
done
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"id":"awrap-0","type":"response","command":"get_state","success":true,"data":{"sessionId":"p1","model":{"provider":"p","id":"m"}}}\n' ;;
    *'"type":"prompt"'*)
      printf 'ok\n' > "$AWRAP_OUT"
      printf '{"type":"agent_settled","aborted":false}\n'
      exit 0 ;;
  esac
done
"#;
    let pi_bin = scratch.executable("pi", mock_pi);

    // Without --mcp-config: minimal args, no --agent-dir, passthrough works.
    let mut command = awrap_raw(&scratch);
    command
        .env("AWRAP_PI_BIN", &pi_bin)
        .env("PI_CODING_AGENT_DIR", &host_agent)
        .args([
            "--harness",
            "pi",
            "--prompt",
            "hi",
            "--",
            "--no-approve",
            "--no-extensions",
        ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let argv = fs::read_to_string(scratch.path("pi-argv.txt")).unwrap();
    let args: Vec<&str> = argv.lines().collect();
    assert_eq!(args, ["--mode", "rpc", "--no-approve", "--no-extensions"]);
    assert!(!scratch.path("agent-dir.txt").exists());

    // With --mcp-config: creates temp --agent-dir, links auth.json only, cleans up.
    let mut command = awrap_raw(&scratch);
    command
        .env("AWRAP_PI_BIN", &pi_bin)
        .env("PI_CODING_AGENT_DIR", &host_agent)
        .args([
            "--harness",
            "pi",
            "--mcp-config",
            mcp_file.to_str().unwrap(),
            "--prompt",
            "hi",
        ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert!(scratch.path("auth-linked").exists());
    assert!(!scratch.path("settings-leaked").exists());
    let agent_dir = fs::read_to_string(scratch.path("agent-dir.txt")).unwrap();
    assert!(
        !std::path::Path::new(&agent_dir).exists(),
        "temp agent-dir leaked: {agent_dir}"
    );
    let mcp = read_json(&scratch.path("captured-mcp.json"));
    assert_eq!(mcp["mcpServers"]["tools"]["exposure"], "direct");
    assert_eq!(mcp["mcpServers"]["tools"]["timeout"], 3600);
}

#[test]
fn generic_acp_harness_passes_mcp_servers_in_session_new() {
    let scratch = Scratch::new("generic-acp");
    let mcp_file = scratch.path("mcp.json");
    fs::write(
        &mcp_file,
        r#"{"mcpServers":{"docs":{"url":"https://example.com/mcp"}}}"#,
    )
    .unwrap();
    let mock_acp = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '%s\n' "$line" > "$FIXTURE_OUT/session-new.json"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"gen-1"}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      printf 'acp-ok\n' > "$AWRAP_OUT"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
    *'"method":"session/close"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;
    let acp_bin = scratch.executable("my-acp", mock_acp);
    let mut command = awrap_raw(&scratch);
    command.args([
        "--harness",
        "acp",
        "--mcp-config",
        mcp_file.to_str().unwrap(),
        "--prompt",
        "hi",
        "--",
        acp_bin.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "acp-ok\n");
    let new_req = read_json(&scratch.path("session-new.json"));
    assert_eq!(new_req["params"]["mcpServers"][0]["type"], "http");
    assert_eq!(new_req["params"]["mcpServers"][0]["name"], "docs");
    assert_eq!(
        new_req["params"]["mcpServers"][0]["url"],
        "https://example.com/mcp"
    );
}

/// A mock `codex app-server`. Responses omit `"jsonrpc"` to match the real
/// server. Enforces sequential `initialize` -> `initialized` -> `thread/start`.
const MOCK_CODEX: &str = r#"#!/bin/sh
set -u
log="$FIXTURE_OUT/codex.log"
printf '%s\n' "$@" > "$FIXTURE_OUT/codex-argv.txt"
[ "$1" = "app-server" ] || { echo "bad argv: $*" >&2; exit 9; }
turn=0
initialized=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$log"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"mock-codex/0.180.0"}}\n' "$id" ;;
    *'"method":"initialized"'*)
      initialized=1 ;;
    *'"method":"thread/start"'*)
      [ "$initialized" = 1 ] || { echo "thread/start before initialized" >&2; exit 8; }
      printf '%s\n' "$line" > "$FIXTURE_OUT/thread-start.json"
      printf '{"id":%s,"result":{"model":"gpt-mock","thread":{"id":"codex-thr-1","path":"%s/rollout.jsonl"}}}\n' "$id" "$FIXTURE_OUT" ;;
    *'"method":"turn/start"'*)
      turn=$((turn + 1))
      printf '%s\n' "$line" > "$FIXTURE_OUT/turn-start-$turn.json"
      printf '{"id":%s,"result":{"turn":{"id":"turn-%s","status":"inProgress"}}}\n' "$id" "$turn"
      printf '{"method":"turn/started","params":{"threadId":"codex-thr-1","turn":{"id":"turn-%s","status":"inProgress"}}}\n' "$turn"
      printf '{"method":"item/agentMessage/delta","params":{"delta":"noisy-delta"}}\n'
      printf '{"method":"item/started","params":{"threadId":"codex-thr-1","item":{"id":"cmd-%s","type":"commandExecution","command":"write out"}}}\n' "$turn"
      printf '{"method":"item/completed","params":{"threadId":"codex-thr-1","item":{"id":"cmd-%s","type":"commandExecution","command":"write out"}}}\n' "$turn"
      printf '{"method":"item/completed","params":{"threadId":"codex-thr-1","item":{"id":"msg-%s","type":"agentMessage","text":"Finished turn %s."}}}\n' "$turn" "$turn"
      if [ "$turn" = 1 ]; then
        printf '{"attempt":1}\n' > "$AWRAP_OUT"
      else
        printf '{"attempt":2}\n' > "$AWRAP_OUT"
      fi
      printf '{"method":"turn/completed","params":{"threadId":"codex-thr-1","turn":{"id":"turn-%s","status":"completed"}}}\n' "$turn" ;;
    *'"method":"turn/interrupt"'*)
      printf '%s\n' "$line" > "$FIXTURE_OUT/interrupt.json" ;;
  esac
done
exit 0
"#;

#[test]
fn codex_handshake_two_round_repair_and_events() {
    let scratch = Scratch::new("codex-repair");
    let codex = scratch.executable("codex", MOCK_CODEX);
    let trace = scratch.path("trace.json");
    let events = scratch.path("events.jsonl");
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--effort",
        "low",
        "--prompt",
        "Write attempt JSON.",
        "--gate",
        "attempt-2",
        "grep -q '\"attempt\":2' \"$AWRAP_CANDIDATE\" || { echo 'need attempt 2' >&2; exit 1; }",
        "--trace",
        trace.to_str().unwrap(),
        "--events",
        events.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "{\"attempt\":2}\n");
    assert!(!outcome.stderr.contains("noisy-delta"));
    for expected in [
        "[codex] session codex-thr-1, model gpt-mock",
        "[tool] shell write out",
        "[text] Finished turn 1.",
        "awrap: attempt 1: gate `attempt-2` failed with exit code 1",
        "awrap: attempt 2: all gates passed",
    ] {
        assert!(
            outcome.stderr.contains(expected),
            "missing {expected} in:\n{}",
            outcome.stderr
        );
    }

    let argv = fs::read_to_string(scratch.path("codex-argv.txt")).unwrap();
    let args: Vec<&str> = argv.lines().collect();
    assert_eq!(args, ["app-server"]);

    let log = fs::read_to_string(scratch.path("codex.log")).unwrap();
    let methods: Vec<String> = log
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            v["method"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "thread/start",
            "turn/start",
            "turn/start"
        ]
    );

    let ts = read_json(&scratch.path("thread-start.json"));
    assert_eq!(ts["params"]["approvalPolicy"], "never");
    assert_eq!(ts["params"]["sandbox"], "danger-full-access");
    assert_eq!(ts["params"]["config"]["model_reasoning_effort"], "low");
    assert!(ts["params"]["config"].get("mcp_servers").is_none());
    assert!(
        ts["params"]["config"]
            .get("sandbox_workspace_write")
            .is_none()
    );

    let first_turn = read_json(&scratch.path("turn-start-1.json"));
    assert_eq!(
        first_turn["params"]["sandboxPolicy"],
        serde_json::json!({ "type": "dangerFullAccess" })
    );

    let repair = read_json(&scratch.path("turn-start-2.json"));
    assert_eq!(repair["params"]["threadId"], "codex-thr-1");
    let repair_text = repair["params"]["input"][0]["text"].as_str().unwrap();
    assert!(repair_text.contains("need attempt 2"), "{repair_text}");

    let trace = read_json(&trace);
    assert_eq!(trace["harness"], "codex");
    assert_eq!(trace["session_id"], "codex-thr-1");
    assert_eq!(
        trace["session_file"],
        scratch.path("rollout.jsonl").to_str().unwrap()
    );
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(trace["soft_budget_reached"], false);
    assert_eq!(trace["soft_steer_sent"], false);
    assert!(
        fs::read_to_string(&events)
            .unwrap()
            .contains("\"method\":\"turn/completed\"")
    );
}

#[test]
fn codex_soft_timeout_sends_turn_steer() {
    let scratch = Scratch::new("codex-steer");
    let mock = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"model":"gpt-mock","thread":{"id":"thr-steer"}}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"t-steer","status":"inProgress"}}}\n' "$id"
      printf '{"method":"turn/started","params":{"threadId":"thr-steer","turn":{"id":"t-steer","status":"inProgress"}}}\n' ;;
    *'"method":"turn/steer"'*)
      printf '%s\n' "$line" > "$FIXTURE_OUT/steer.json"
      # Simulate race failure: turn/steer error must not fail the run.
      printf '{"id":%s,"error":{"code":-32000,"message":"turn already ending"}}\n' "$id"
      printf 'steered-ok\n' > "$AWRAP_OUT"
      printf '{"method":"turn/completed","params":{"threadId":"thr-steer","turn":{"id":"t-steer","status":"completed"}}}\n' ;;
  esac
done
"#;
    let codex = scratch.executable("codex", mock);
    let trace = scratch.path("trace.json");
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--soft-timeout",
        "200ms",
        "--hard-timeout",
        "10s",
        "--prompt",
        "Wait for steer.",
        "--trace",
        trace.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "steered-ok\n");
    assert!(
        outcome.stderr.contains("turn/steer ignored"),
        "{}",
        outcome.stderr
    );
    let steer = read_json(&scratch.path("steer.json"));
    assert_eq!(steer["params"]["threadId"], "thr-steer");
    assert_eq!(steer["params"]["expectedTurnId"], "t-steer");
    assert!(
        steer["params"]["input"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[SOFT BUDGET]")
    );
    let trace = read_json(&trace);
    assert_eq!(trace["soft_budget_reached"], true);
    assert_eq!(trace["soft_steer_sent"], true);
}

#[test]
fn codex_turn_failed_exits_1_and_records_turn_error() {
    let scratch = Scratch::new("codex-fail");
    let mock = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"model":"gpt-mock","thread":{"id":"thr-fail"}}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"t-fail","status":"inProgress"}}}\n' "$id"
      printf '{"method":"turn/completed","params":{"threadId":"thr-fail","turn":{"id":"t-fail","status":"failed","error":{"message":"upstream overloaded"}}}}\n' ;;
  esac
done
"#;
    let codex = scratch.executable("codex", mock);
    let trace = scratch.path("trace.json");
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--prompt",
        "Fail this turn.",
        "--trace",
        trace.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(1));
    assert!(outcome.stdout.is_empty());
    let trace = read_json(&trace);
    assert_eq!(trace["exit_code"], 1);
    assert_eq!(trace["attempts"][0]["turn_error"], "upstream overloaded");
}

#[test]
fn codex_mcp_config_injected_in_thread_start_config() {
    let scratch = Scratch::new("codex-mcp");
    let mcp_file = scratch.path("mcp.json");
    fs::write(
        &mcp_file,
        r#"{"mcpServers":{"tools":{"command":"echo","args":["hi"],"env":{"K":"V"},"cwd":"/tmp"},"docs":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer tok"}}}}"#,
    )
    .unwrap();
    let codex = scratch.executable("codex", MOCK_CODEX);
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--mcp-config",
        mcp_file.to_str().unwrap(),
        "--prompt",
        "Run with MCP.",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let ts = read_json(&scratch.path("thread-start.json"));
    assert_eq!(
        ts["params"]["config"]["mcp_servers"]["tools"],
        serde_json::json!({
            "command": "echo",
            "args": ["hi"],
            "env": {"K": "V"},
            "cwd": "/tmp",
            "tool_timeout_sec": 3600
        })
    );
    assert_eq!(
        ts["params"]["config"]["mcp_servers"]["docs"],
        serde_json::json!({
            "url": "https://example.com/mcp",
            "http_headers": {"Authorization": "Bearer tok"},
            "tool_timeout_sec": 3600
        })
    );
}

#[test]
fn codex_hard_timeout_sends_turn_interrupt() {
    let scratch = Scratch::new("codex-interrupt");
    let mock = r#"#!/bin/sh
set -u
trap '' TERM
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"model":"gpt-mock","thread":{"id":"thr-int"}}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"t-int","status":"inProgress"}}}\n' "$id"
      printf '{"method":"turn/started","params":{"threadId":"thr-int","turn":{"id":"t-int","status":"inProgress"}}}\n' ;;
    *'"method":"turn/interrupt"'*)
      printf '%s\n' "$line" > "$FIXTURE_OUT/interrupt.json"
      exit 0 ;;
  esac
done
"#;
    let codex = scratch.executable("codex", mock);
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--hard-timeout",
        "600ms",
        "--prompt",
        "Hang until interrupted.",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(124));
    let interrupt = read_json(&scratch.path("interrupt.json"));
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(interrupt["params"]["threadId"], "thr-int");
    assert_eq!(interrupt["params"]["turnId"], "t-int");
}

#[test]
fn codex_thread_start_and_turn_start_errors_exit_1() {
    let scratch = Scratch::new("codex-start-err");
    let mock_thread_err = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"error":{"code":-32600,"message":"invalid thread config"}}\n' "$id" ;;
  esac
done
"#;
    let codex = scratch.executable("codex-thr-err", mock_thread_err);
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--prompt",
        "Fail thread start.",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(1));
    assert!(outcome.stderr.contains("invalid thread config"));

    let mock_turn_err = r#"#!/bin/sh
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"model":"gpt-mock","thread":{"id":"thr-te"}}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"error":{"code":-32000,"message":"model quota exceeded"}}\n' "$id" ;;
  esac
done
"#;
    let codex = scratch.executable("codex-turn-err", mock_turn_err);
    let trace = scratch.path("turn-err-trace.json");
    let mut command = awrap_raw(&scratch);
    command.env("AWRAP_CODEX_BIN", &codex).args([
        "--harness",
        "codex",
        "--prompt",
        "Fail turn start.",
        "--trace",
        trace.to_str().unwrap(),
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(1));
    let trace = read_json(&trace);
    assert_eq!(trace["attempts"][0]["turn_error"], "model quota exceeded");
}
