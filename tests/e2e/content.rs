//! Content mode: the agent writes `$AWRAP_OUT`; gates run after each turn.

use std::fs;
use std::time::Duration;

use serde_json::Value;

use crate::support::*;

const NEEDS_FIXED: &str =
    "grep -q fixed \"$AWRAP_CANDIDATE\" || { echo 'candidate must contain: fixed' >&2; exit 1; }";

#[test]
fn one_pass_delivers_clean_stdout_trace_and_events() {
    let scratch = Scratch::new("one-pass");
    let script = scratch.script(
        r#"await prompt || exit 9
case "$line" in *'$AWRAP_OUT'*) ;; *) exit 8 ;; esac
turn_start
emit '{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"echo   hi"}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Wro"}}'
emit '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Wrote\nthe file."}]}}'
printf 'hello\n' > "$AWRAP_OUT"
echo "fixture stderr" >&2
settle
await prompt && exit 7
exit 0"#,
    );
    let trace = scratch.path("trace.json");
    let events = scratch.path("events.jsonl");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "nonempty",
                "test -s \"$AWRAP_CANDIDATE\"",
                "--trace",
                trace.to_str().unwrap(),
                "--events",
                events.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "hello\n");
    for expected in [
        "[fixture] session fx-session, model fixture/scripted",
        "[tool] bash echo hi",
        "[text] Wrote the file.",
        "fixture stderr",
        "awrap: attempt 1: all gates passed",
    ] {
        assert!(outcome.stderr.contains(expected), "missing {expected}");
    }
    // Token deltas and raw JSON never reach stderr.
    assert!(!outcome.stderr.contains("text_delta"));
    assert!(!outcome.stderr.contains("\"type\""));

    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "accepted");
    assert_eq!(trace["exit_code"], 0);
    assert_eq!(trace["session_id"], "fx-session");
    assert_eq!(
        trace["session_file"],
        scratch.path("session.jsonl").to_str().unwrap()
    );
    assert_eq!(trace["soft_budget_reached"], false);
    assert_eq!(trace["soft_steer_sent"], false);
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(trace["attempts"][0]["result"], "accepted");

    let events = fs::read_to_string(&events).unwrap();
    let kinds: Vec<String> = events
        .lines()
        .map(|l| {
            let value: Value = serde_json::from_str(l).unwrap();
            value["type"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "response",
            "agent_start",
            "tool_execution_start",
            "message_update",
            "message_end",
            "agent_settled"
        ]
    );
}

#[test]
fn gate_failure_feedback_drives_repair_in_same_session() {
    let scratch = Scratch::new("repair");
    let script = scratch.script(
        r#"await prompt || exit 9
printf 'broken\n' > "$AWRAP_OUT"
settle
await prompt || exit 6
printf '%s\n' "$line" > "$FIXTURE_OUT/feedback.json"
printf 'fixed version\n' > "$AWRAP_OUT"
settle
await prompt
exit 0"#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "needs-fixed",
                NEEDS_FIXED,
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "fixed version\n");
    let feedback: Value = read_json(&scratch.path("feedback.json"));
    assert_eq!(feedback["type"], "prompt");
    let message = feedback["message"].as_str().unwrap();
    assert!(message.contains("attempt 1 was rejected"), "{message}");
    assert!(message.contains("Gate `needs-fixed` failed with exit code 1"));
    assert!(message.contains("candidate must contain: fixed"));
    assert!(message.contains("Attempts remaining: 2 of 3"));
    assert!(!message.contains("[SOFT BUDGET]"));

    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "accepted");
    assert_eq!(trace["soft_budget_reached"], false);
    let attempts = trace["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["result"], "rejected");
    assert_eq!(attempts[0]["gates"][0]["name"], "needs-fixed");
    assert_eq!(attempts[0]["gates"][0]["exit_code"], 1);
    assert_eq!(attempts[1]["result"], "accepted");
}

#[test]
fn missing_output_is_reported_and_repaired() {
    let scratch = Scratch::new("missing-repair");
    let script = scratch.script(
        r#"await prompt || exit 9
settle
await prompt || exit 6
printf '%s\n' "$line" > "$FIXTURE_OUT/feedback.json"
printf 'late\n' > "$AWRAP_OUT"
settle
await prompt
exit 0"#,
    );
    let outcome = run(awrap(&scratch, &script, &[]), TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "late\n");
    let feedback = read_json(&scratch.path("feedback.json"));
    let message = feedback["message"].as_str().unwrap();
    assert!(message.contains("does not exist"), "{message}");
    assert!(message.contains("$AWRAP_OUT"), "{message}");
}

#[test]
fn never_writing_output_exits_4() {
    let scratch = Scratch::new("missing-exhausted");
    let script = scratch.script("while await prompt; do settle; done\nexit 0");
    let out = scratch.path("out.txt");
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--max-attempts",
                "2",
                "--out",
                out.to_str().unwrap(),
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(4));
    assert!(outcome.stdout.is_empty());
    assert!(!out.exists());
    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "no_output");
    assert_eq!(trace["exit_code"], 4);
    let attempts = trace["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["result"], "no_candidate");
}

#[test]
fn exhausted_attempts_exit_3_and_keep_old_out() {
    let scratch = Scratch::new("exhausted");
    let script = scratch
        .script("while await prompt; do printf 'bad\\n' > \"$AWRAP_OUT\"; settle; done\nexit 0");
    let out = scratch.path("out.txt");
    fs::write(&out, "old").unwrap();
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "never",
                "false",
                "--max-attempts",
                "2",
                "--out",
                out.to_str().unwrap(),
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(3));
    assert!(outcome.stdout.is_empty());
    assert_eq!(fs::read_to_string(&out).unwrap(), "old");
    assert!(outcome.elapsed < Duration::from_secs(20));
    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "attempts_exhausted");
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 2);
    // The last attempt was announced as the last one.
    assert_eq!(trace["soft_budget_reached"], true);
}

#[test]
fn soft_timeout_steers_the_running_turn() {
    let scratch = Scratch::new("steer");
    let script = scratch.script(
        r#"await prompt || exit 9
turn_start
await steer || exit 5
printf '%s\n' "$line" > "$FIXTURE_OUT/steer.json"
printf 'done\n' > "$AWRAP_OUT"
settle
await prompt
exit 0"#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--soft-timeout",
                "1s",
                "--hard-timeout",
                "30s",
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "done\n");
    let steer = read_json(&scratch.path("steer.json"));
    assert_eq!(steer["type"], "steer");
    assert!(steer["message"].as_str().unwrap().contains("[SOFT BUDGET]"));
    assert!(outcome.stderr.contains("steering the agent"));
    let trace = read_json(&trace);
    assert_eq!(trace["soft_budget_reached"], true);
    assert_eq!(trace["soft_steer_sent"], true);
    assert_eq!(trace["exit_code"], 0);
}

#[test]
fn prompt_piped_on_stdin_flows_through_as_a_filter() {
    let scratch = Scratch::new("stdin");
    let script = scratch.script(
        r#"await prompt || exit 9
printf '%s\n' "$line" > "$FIXTURE_OUT/prompt.json"
printf 'summary\n' > "$AWRAP_OUT"
settle
await prompt
exit 0"#,
    );
    let outcome = run_with_stdin(
        awrap_fixture(&scratch, &script),
        Some(b"Summarize the input.\n"),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "summary\n");
    let prompt = read_json(&scratch.path("prompt.json"));
    assert!(
        prompt["message"]
            .as_str()
            .unwrap()
            .starts_with("Summarize the input.\n")
    );

    // An empty pipe is a validation error.
    let outcome = run_with_stdin(awrap_fixture(&scratch, &script), Some(b" \n"), TIMEOUT);
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stdout.is_empty());
}

#[test]
fn out_file_is_replaced_atomically() {
    let scratch = Scratch::new("atomic");
    let out_dir = scratch.path("outdir");
    fs::create_dir_all(&out_dir).unwrap();
    let out = out_dir.join("result.txt");
    fs::write(&out, "old").unwrap();
    let script = scratch.script(
        "await prompt || exit 9\nprintf 'new content' > \"$AWRAP_OUT\"\nsettle\nawait prompt\nexit 0",
    );
    let outcome = run(
        awrap(&scratch, &script, &["--out", out.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert!(outcome.stdout.is_empty());
    assert_eq!(fs::read_to_string(&out).unwrap(), "new content");
    let entries: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["result.txt"]);
}

#[test]
fn hard_timeout_kills_the_tree_including_detached_descendants() {
    let scratch = Scratch::new("hard");
    let script = scratch.script(
        r#"sleep 300 &
echo $! > "$FIXTURE_OUT/grandchild.pid"
setsid sh -c 'echo $$ > "$FIXTURE_OUT/detached.pid"; exec sleep 300' > /dev/null 2>&1 < /dev/null &
while [ ! -s "$FIXTURE_OUT/detached.pid" ]; do sleep 0.05; done
echo $$ > "$FIXTURE_OUT/child.pid"
sleep 300"#,
    );
    let outcome = run(awrap(&scratch, &script, &["--hard-timeout", "2s"]), TIMEOUT);
    assert_eq!(outcome.code, Some(124));
    assert!(outcome.stdout.is_empty());
    assert!(
        outcome.elapsed < Duration::from_secs(15),
        "{:?}",
        outcome.elapsed
    );
    for name in ["child", "grandchild", "detached"] {
        let pid = fs::read_to_string(scratch.path(&format!("{name}.pid"))).unwrap();
        assert_gone(name, &pid);
    }
}

#[test]
fn skip_unless_controls_whether_harness_runs() {
    let scratch = Scratch::new("skip");
    let script = scratch.script(
        r#"touch "$FIXTURE_OUT/ran"
await prompt || exit 9
printf ran > "$AWRAP_OUT"
settle
await prompt
exit 0"#,
    );
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &["--skip-unless", "echo checking; false"],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert!(outcome.stdout.is_empty());
    assert!(!scratch.path("ran").exists());
    assert!(outcome.stderr.contains("checking"));

    let outcome = run(
        awrap(&scratch, &script, &["--skip-unless", "true"]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "ran");
    assert!(scratch.path("ran").exists());
}

#[test]
fn validation_errors_exit_2() {
    let scratch = Scratch::new("validation");
    let script = scratch.script("exit 0");
    let outcome = run(
        awrap(&scratch, &script, &["--isolate", "worktree"]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stdout.is_empty());

    let outcome = run(awrap(&scratch, &script, &["--spec", "spec.yaml"]), TIMEOUT);
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stdout.is_empty());

    // No prompt anywhere and an empty stdin.
    let outcome = run(awrap_fixture(&scratch, &script), TIMEOUT);
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stdout.is_empty());
}

#[test]
fn prompt_rejection_and_retry_failure_exit_1_with_turn_error_in_trace() {
    let scratch = Scratch::new("turn-error-prompt");
    let script = scratch.script(
        r#"await prompt || exit 9
emit '{"id":"awrap-1","type":"response","command":"prompt","success":false,"error":"no model configured"}'
await prompt && exit 8
exit 0"#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(&scratch, &script, &["--trace", trace.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(1));
    assert!(outcome.stdout.is_empty());
    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "exec_error");
    assert_eq!(trace["exit_code"], 1);
    let attempts = trace["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["turn_error"], "no model configured");

    let scratch2 = Scratch::new("turn-error-retry");
    let script2 = scratch2.script(
        r#"await prompt || exit 9
emit '{"type":"auto_retry_end","success":false,"attempt":3,"finalError":"529 overloaded"}'
settle
await prompt && exit 8
exit 0"#,
    );
    let trace2 = scratch2.path("trace.json");
    let outcome2 = run(
        awrap(&scratch2, &script2, &["--trace", trace2.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome2.code, Some(1));
    assert!(outcome2.stdout.is_empty());
    let trace2 = read_json(&trace2);
    assert_eq!(trace2["stop_cause"]["kind"], "exec_error");
    assert_eq!(trace2["attempts"][0]["turn_error"], "529 overloaded");

    let scratch3 = Scratch::new("turn-error-message-end");
    let script3 = scratch3.script(
        r#"await prompt || exit 9
emit '{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"OAuth refresh failed"}}'
settle
await prompt && exit 8
exit 0"#,
    );
    let trace3 = scratch3.path("trace.json");
    let outcome3 = run(
        awrap(&scratch3, &script3, &["--trace", trace3.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome3.code, Some(1));
    assert!(outcome3.stdout.is_empty());
    let trace3 = read_json(&trace3);
    assert_eq!(trace3["stop_cause"]["kind"], "exec_error");
    assert_eq!(trace3["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(trace3["attempts"][0]["turn_error"], "OAuth refresh failed");
}

#[test]
fn rpc_harness_exit_before_first_turn_exits_4_with_exit_code_in_trace() {
    let scratch = Scratch::new("early-exit");
    let script = scratch.script("exit 3");
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(&scratch, &script, &["--trace", trace.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(4));
    assert!(outcome.stdout.is_empty());
    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "no_output");
    assert_eq!(trace["harness_exit_code"], 3);
}
