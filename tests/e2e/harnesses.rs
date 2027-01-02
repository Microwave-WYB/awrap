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
