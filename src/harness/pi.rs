//! `pi --mode rpc`: newline-delimited JSON commands on stdin, responses and
//! events on stdout.
//!
//! awrap sends `get_state` (for the native session id and file), then
//! `prompt`. `agent_settled` ends a turn. A soft timeout sends `steer`; a
//! failed attempt sends the next `prompt`. The session file is kept.

use serde::Serialize;
use serde_json::Value;

use super::{LaunchContext, LaunchPlan, Output, SessionInfo, base_env, base_env_remove, text_line};

pub fn plan(extra_args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    let mut args: Vec<std::ffi::OsString> = vec!["--mode".into(), "rpc".into()];
    if let Some(model) = ctx.model {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(effort) = ctx.effort {
        args.push("--thinking".into());
        args.push(effort.as_str().into());
    }
    if let Some(dir) = ctx.session_dir {
        args.push("--session-dir".into());
        args.push(dir.into());
    }
    if let Some(dir) = ctx.pi_agent_dir {
        args.push("--agent-dir".into());
        args.push(dir.into());
    }
    args.extend(extra_args.iter().map(Into::into));
    LaunchPlan {
        program: ctx.host.pi_bin.clone().unwrap_or_else(|| "pi".into()),
        args,
        env: base_env(ctx),
        env_remove: base_env_remove(),
        cwd: ctx.cwd.to_path_buf(),
    }
}

#[derive(Debug, Serialize)]
struct Command<'a> {
    id: String,
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

/// Encoder and decoder for the pi RPC protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiCodec {
    /// Prefix of `[<label>] session ...` lines.
    label: &'static str,
    next_id: u64,
    /// Whether a turn started and has not ended yet.
    turn_active: bool,
    /// The last failure reported during the current turn.
    turn_error: Option<String>,
}

impl PiCodec {
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
            next_id: 0,
            turn_active: false,
            turn_error: None,
        }
    }

    fn command(&mut self, kind: &str, message: Option<&str>) -> Output {
        let id = format!("awrap-{}", self.next_id);
        self.next_id += 1;
        let mut bytes = serde_json::to_vec(&Command { id, kind, message }).unwrap_or_default();
        bytes.push(b'\n');
        Output::Send(bytes)
    }

    pub fn start(&mut self, prompt: &str) -> Vec<Output> {
        let state = self.command("get_state", None);
        let mut out = vec![state];
        out.extend(self.prompt(prompt));
        out
    }

    pub fn prompt(&mut self, text: &str) -> Vec<Output> {
        self.turn_active = true;
        self.turn_error = None;
        vec![self.command("prompt", Some(text))]
    }

    pub fn steer(&mut self, text: &str) -> Vec<Output> {
        if !self.turn_active {
            return vec![];
        }
        vec![
            self.command("steer", Some(text)),
            Output::Log("awrap: soft timeout reached; steering the agent to wrap up".into()),
        ]
    }

    fn end_turn(&mut self, error: Option<String>) -> Vec<Output> {
        if !self.turn_active {
            return vec![];
        }
        self.turn_active = false;
        let error = error.or(self.turn_error.take());
        vec![Output::TurnEnded { error }]
    }

    pub fn on_line(&mut self, line: &[u8]) -> Vec<Output> {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            let text = String::from_utf8_lossy(line);
            return match text.trim() {
                "" => vec![],
                text => vec![Output::Log(format!(
                    "[{}] {}",
                    self.label,
                    super::short(text, 400)
                ))],
            };
        };
        let kind = value["type"].as_str().unwrap_or_default();
        match kind {
            "response" => self.on_response(&value),
            "agent_settled" => {
                let error = value["aborted"]
                    .as_bool()
                    .filter(|aborted| *aborted)
                    .map(|_| "the agent run was aborted".to_string());
                self.end_turn(error)
            }
            "tool_execution_start" => vec![Output::Log(super::tool_line(
                value["toolName"].as_str().unwrap_or("tool"),
                &value["args"],
            ))],
            "message_end" => {
                let message = &value["message"];
                let mut out = Vec::new();
                if message["role"] == "assistant" {
                    match message["stopReason"].as_str() {
                        Some("error") => {
                            let error = message["errorMessage"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("assistant turn failed")
                                .to_string();
                            out.push(Output::Log(format!(
                                "[{}] error: {}",
                                self.label,
                                super::short(&error, 200)
                            )));
                            self.turn_error = Some(error);
                        }
                        Some(reason) if reason != "pending" => {
                            // A later completed assistant message supersedes an earlier transient error.
                            self.turn_error = None;
                        }
                        _ => {}
                    }
                }
                if let Some(line) = assistant_text(message).and_then(|text| text_line(&text)) {
                    out.push(Output::Log(line));
                }
                out
            }
            "auto_retry_start" => vec![Output::Log(format!(
                "[retry] attempt {}/{} after error: {}",
                value["attempt"],
                value["maxAttempts"],
                super::short(value["errorMessage"].as_str().unwrap_or("unknown"), 200)
            ))],
            "auto_retry_end" if value["success"] == Value::Bool(true) => {
                self.turn_error = None;
                vec![]
            }
            "auto_retry_end" if value["success"] == Value::Bool(false) => {
                let error = value["finalError"]
                    .as_str()
                    .unwrap_or("automatic retries failed")
                    .to_string();
                let log = format!("[retry] gave up: {}", super::short(&error, 200));
                self.turn_error = Some(error);
                vec![Output::Log(log)]
            }
            _ => vec![],
        }
    }

    fn on_response(&mut self, value: &Value) -> Vec<Output> {
        let success = value["success"].as_bool().unwrap_or(false);
        let error = || {
            value["error"]
                .as_str()
                .unwrap_or("request rejected")
                .to_string()
        };
        match value["command"].as_str().unwrap_or_default() {
            "get_state" if success => {
                let data = &value["data"];
                let info = SessionInfo {
                    id: data["sessionId"].as_str().map(str::to_string),
                    file: data["sessionFile"].as_str().map(str::to_string),
                };
                let model = model_name(&data["model"]);
                vec![
                    Output::Log(format!(
                        "[{}] session {}, model {}",
                        self.label,
                        info.id.as_deref().unwrap_or("unknown"),
                        model.as_deref().unwrap_or("default")
                    )),
                    Output::Session(info),
                ]
            }
            "get_state" => vec![Output::Log(format!(
                "awrap: {} get_state failed: {}",
                self.label,
                error()
            ))],
            "prompt" if !success => {
                let error = error();
                let mut out = vec![Output::Log(format!("awrap: prompt rejected: {error}"))];
                out.extend(self.end_turn(Some(error)));
                out
            }
            // A prompt consumed by an input handler starts no run.
            "prompt" if value["data"]["disposition"] == "handled" => self.end_turn(None),
            "steer" if !success => {
                vec![Output::Log(format!("awrap: steer rejected: {}", error()))]
            }
            _ => vec![],
        }
    }
}

fn model_name(model: &Value) -> Option<String> {
    match (model["provider"].as_str(), model["id"].as_str()) {
        (Some(provider), Some(id)) => Some(format!("{provider}/{id}")),
        (None, Some(id)) => Some(id.to_string()),
        _ => model.as_str().map(str::to_string),
    }
}

/// The text blocks of an assistant message, joined.
fn assistant_text(message: &Value) -> Option<String> {
    if message["role"] != "assistant" {
        return None;
    }
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    Some(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::Fixture;
    use super::*;

    fn sent(outputs: &[Output]) -> Vec<Value> {
        outputs
            .iter()
            .filter_map(|o| match o {
                Output::Send(bytes) => {
                    assert_eq!(bytes.last(), Some(&b'\n'));
                    Some(serde_json::from_slice(bytes).unwrap())
                }
                _ => None,
            })
            .collect()
    }

    fn logs(outputs: &[Output]) -> Vec<String> {
        outputs
            .iter()
            .filter_map(|o| match o {
                Output::Log(line) => Some(line.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn plan_keeps_sessions_and_passes_options() {
        let fixture = Fixture::new(HostEnv::default());
        let plan = plan(
            &["--no-approve".into(), "--no-extensions".into()],
            &fixture.ctx(false),
        );
        assert_eq!(plan.program, "pi");
        let args = plan.args_lossy();
        assert_eq!(
            args,
            [
                "--mode",
                "rpc",
                "--model",
                "provider/model",
                "--thinking",
                "high",
                "--session-dir",
                "/work/sessions",
                "--no-approve",
                "--no-extensions"
            ]
        );
        assert!(!args.iter().any(|a| a == "--no-session"));
        assert!(!args.iter().any(|a| a == "--agent-dir"));
        assert_eq!(
            plan.env_value("AWRAP_OUT"),
            Some(std::ffi::OsStr::new("/work/.tmp/awrap-x/candidate"))
        );

        let mut ctx = fixture.ctx(false);
        let agent_dir = std::path::Path::new("/work/.tmp/awrap-x/pi-agent");
        ctx.pi_agent_dir = Some(agent_dir);
        let plan = super::plan(&[], &ctx);
        assert_eq!(
            plan.args_lossy(),
            [
                "--mode",
                "rpc",
                "--model",
                "provider/model",
                "--thinking",
                "high",
                "--session-dir",
                "/work/sessions",
                "--agent-dir",
                "/work/.tmp/awrap-x/pi-agent"
            ]
        );

        let host = HostEnv {
            pi_bin: Some("/opt/pi".into()),
            ..HostEnv::default()
        };
        let fixture = Fixture::new(host);
        assert_eq!(super::plan(&[], &fixture.ctx(true)).program, "/opt/pi");
    }

    #[test]
    fn start_sends_get_state_then_prompt() {
        let mut codec = PiCodec::new("pi");
        let out = codec.start("do it");
        let commands = sent(&out);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["type"], "get_state");
        assert_eq!(commands[0]["id"], "awrap-0");
        assert_eq!(commands[1]["type"], "prompt");
        assert_eq!(commands[1]["id"], "awrap-1");
        assert_eq!(commands[1]["message"], "do it");
    }

    #[test]
    fn get_state_reports_session() {
        let mut codec = PiCodec::new("pi");
        codec.start("x");
        let out = codec.on_line(br#"{"id":"awrap-0","type":"response","command":"get_state","success":true,"data":{"sessionId":"s1","sessionFile":"/s/s1.jsonl","model":{"provider":"p","id":"m"}}}"#);
        assert!(out.contains(&Output::Session(SessionInfo {
            id: Some("s1".into()),
            file: Some("/s/s1.jsonl".into()),
        })));
        assert_eq!(logs(&out), ["[pi] session s1, model p/m"]);
    }

    #[test]
    fn agent_settled_ends_turn_once() {
        let mut codec = PiCodec::new("pi");
        codec.start("x");
        assert!(codec.on_line(br#"{"type":"agent_start"}"#).is_empty());
        assert!(
            codec
                .on_line(br#"{"type":"agent_end","messages":[],"willRetry":false}"#)
                .is_empty()
        );
        let out = codec.on_line(br#"{"type":"agent_settled","aborted":false}"#);
        assert_eq!(out, vec![Output::TurnEnded { error: None }]);
        assert!(
            codec
                .on_line(br#"{"type":"agent_settled","aborted":false}"#)
                .is_empty()
        );
    }

    #[test]
    fn steer_only_during_a_turn() {
        let mut codec = PiCodec::new("pi");
        codec.start("x");
        let out = codec.steer("[SOFT BUDGET] wrap up");
        let commands = sent(&out);
        assert_eq!(commands[0]["type"], "steer");
        assert_eq!(commands[0]["message"], "[SOFT BUDGET] wrap up");
        codec.on_line(br#"{"type":"agent_settled","aborted":false}"#);
        assert!(codec.steer("late").is_empty());
        let commands = sent(&codec.prompt("repair"));
        assert_eq!(commands[0]["type"], "prompt");
        assert_eq!(commands[0]["message"], "repair");
    }

    #[test]
    fn errors_end_or_annotate_the_turn() {
        let mut codec = PiCodec::new("pi");
        codec.start("x");
        let out = codec.on_line(
            br#"{"id":"awrap-1","type":"response","command":"prompt","success":false,"error":"no model"}"#,
        );
        assert!(out.contains(&Output::TurnEnded {
            error: Some("no model".into())
        }));

        codec.prompt("again");
        let out = codec.on_line(
            br#"{"type":"auto_retry_end","success":false,"attempt":3,"finalError":"529 overloaded"}"#,
        );
        assert_eq!(logs(&out), ["[retry] gave up: 529 overloaded"]);
        let out = codec.on_line(br#"{"type":"agent_settled","aborted":false}"#);
        assert_eq!(
            out,
            vec![Output::TurnEnded {
                error: Some("529 overloaded".into())
            }]
        );

        codec.prompt("handled");
        let out = codec.on_line(br#"{"id":"awrap-4","type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}"#);
        assert_eq!(out, vec![Output::TurnEnded { error: None }]);

        // Non-retried assistant error on message_end (e.g., expired OAuth) is preserved until agent_settled.
        codec.prompt("oauth-fail");
        let out = codec.on_line(
            br#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"OAuth refresh failed"}}"#,
        );
        assert_eq!(logs(&out), ["[pi] error: OAuth refresh failed"]);
        let out = codec.on_line(br#"{"type":"agent_settled","aborted":false}"#);
        assert_eq!(
            out,
            vec![Output::TurnEnded {
                error: Some("OAuth refresh failed".into())
            }]
        );

        // A transient error cleared by a subsequent successful assistant message does not fail the turn.
        codec.prompt("recovered");
        codec.on_line(
            br#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"transient"}}"#,
        );
        codec.on_line(br#"{"type":"auto_retry_end","success":true,"attempt":2}"#);
        codec.on_line(
            br#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"stopReason":"stop"}}"#,
        );
        let out = codec.on_line(br#"{"type":"agent_settled","aborted":false}"#);
        assert_eq!(out, vec![Output::TurnEnded { error: None }]);
    }

    #[test]
    fn progress_lines_are_short_summaries() {
        let mut codec = PiCodec::new("pi");
        codec.start("x");
        let out = codec.on_line(br#"{"type":"tool_execution_start","toolCallId":"c","toolName":"bash","args":{"command":"cargo   test\n--all"}}"#);
        assert_eq!(logs(&out), ["[tool] bash cargo test --all"]);
        // Token deltas stay silent; the final message is summarized once.
        let delta = br#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hel"}}"#;
        assert!(codec.on_line(delta).is_empty());
        let out = codec.on_line(br#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"All done.\nWrote the file."}]}}"#);
        assert_eq!(logs(&out), ["[text] All done. Wrote the file."]);
        let out =
            codec.on_line(br#"{"type":"message_end","message":{"role":"user","content":"hi"}}"#);
        assert!(out.is_empty());
        let out = codec.on_line(br#"{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":2000,"errorMessage":"529 overloaded"}"#);
        assert_eq!(
            logs(&out),
            ["[retry] attempt 1/3 after error: 529 overloaded"]
        );
        assert_eq!(logs(&codec.on_line(b"not json")), ["[pi] not json"]);
    }
}
