//! Agent Client Protocol (ACP) driver over stdio JSON-RPC 2.0.
//!
//! Built-in preset `agy` launches `agy acp --stdio --dangerously-skip-permissions`
//! plus any trailing extra args. The generic `acp` harness runs any command
//! speaking ACP over stdio (for example `claude-agent-acp`, `codex-acp`,
//! `gemini --acp`, `opencode acp`).
//!
//! The handshake is strictly sequential: `initialize`, then (after its
//! response) `session/new` (carrying `mcpServers`), then optional
//! `session/set_config_option` calls for `model` and `thought_level`, then
//! `session/prompt`. The response to `session/prompt` ends the turn.
//! Permission requests are granted with the first allow option, or answered
//! with `cancelled` when none is offered.

use std::path::Path;

use serde_json::{Value, json};

use super::{LaunchContext, LaunchPlan, Output, SessionInfo, base_env, base_env_remove, text_line};
use crate::config::Effort;

pub fn plan_agy(extra_args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    let mut args: Vec<std::ffi::OsString> = vec![
        "acp".into(),
        "--stdio".into(),
        "--dangerously-skip-permissions".into(),
    ];
    args.extend(extra_args.iter().map(Into::into));
    LaunchPlan {
        program: ctx.host.agy_bin.clone().unwrap_or_else(|| "agy".into()),
        args,
        env: base_env(ctx),
        env_remove: base_env_remove(),
        cwd: ctx.cwd.to_path_buf(),
    }
}

pub fn plan_cmd(program: &str, args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    LaunchPlan {
        program: program.into(),
        args: args.iter().map(Into::into).collect(),
        env: base_env(ctx),
        env_remove: base_env_remove(),
        cwd: ctx.cwd.to_path_buf(),
    }
}

/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Initializing { id: u64 },
    CreatingSession { id: u64 },
    Configuring { id: u64, option: &'static str },
    Idle,
    Prompting { id: u64 },
    Closed,
}

/// Encoder and decoder for the ACP client side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpCodec {
    /// Prefix of log lines (`"agy"` or `"acp"`).
    label: &'static str,
    cwd: String,
    model: Option<String>,
    mcp_servers: Value,
    phase: Phase,
    next_id: u64,
    session_id: Option<String>,
    /// Config options still to set, in order: (configId, value).
    config: Vec<(&'static str, String)>,
    /// A prompt waiting for the handshake to finish.
    queued_prompt: Option<String>,
    /// Assistant text chunks not yet printed.
    text: String,
}

impl AcpCodec {
    pub fn new(
        label: &'static str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<Effort>,
        mcp_servers: Value,
    ) -> Self {
        let mut config = Vec::new();
        if let Some(model) = model {
            config.push(("model", model.to_string()));
        }
        if let Some(effort) = effort {
            config.push(("thought_level", effort.as_str().to_string()));
        }
        Self {
            label,
            cwd: cwd.to_string_lossy().into_owned(),
            model: model.map(str::to_string),
            mcp_servers,
            phase: Phase::Idle,
            next_id: 1,
            session_id: None,
            config,
            queued_prompt: None,
            text: String::new(),
        }
    }

    fn line(value: &Value) -> Output {
        let mut bytes = serde_json::to_vec(value).unwrap_or_default();
        bytes.push(b'\n');
        Output::Send(bytes)
    }

    fn request(&mut self, method: &str, params: Value) -> (u64, Output) {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        (id, Self::line(&message))
    }

    pub fn start(&mut self, prompt: &str) -> Vec<Output> {
        self.queued_prompt = Some(prompt.to_string());
        let (id, out) = self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "awrap", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
        self.phase = Phase::Initializing { id };
        vec![out]
    }

    pub fn prompt(&mut self, text: &str) -> Vec<Output> {
        if self.phase != Phase::Idle {
            self.queued_prompt = Some(text.to_string());
            return vec![];
        }
        self.send_prompt(text.to_string())
    }

    fn send_prompt(&mut self, text: String) -> Vec<Output> {
        let session = self.session_id.clone().unwrap_or_default();
        let (id, out) = self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
        self.phase = Phase::Prompting { id };
        vec![out]
    }

    pub fn close(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        if let Some(session) = self.session_id.clone() {
            if matches!(self.phase, Phase::Prompting { .. }) {
                out.push(Self::line(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": {"sessionId": session},
                })));
            }
            let (_, close) = self.request("session/close", json!({"sessionId": session}));
            out.push(close);
        }
        self.phase = Phase::Closed;
        out
    }

    /// Set the next config option, or send the queued prompt.
    fn advance(&mut self) -> Vec<Output> {
        if !self.config.is_empty() {
            let (option, value) = self.config.remove(0);
            let session = self.session_id.clone().unwrap_or_default();
            let (id, out) = self.request(
                "session/set_config_option",
                json!({"sessionId": session, "configId": option, "value": value}),
            );
            self.phase = Phase::Configuring { id, option };
            return vec![out];
        }
        self.phase = Phase::Idle;
        match self.queued_prompt.take() {
            Some(prompt) => self.send_prompt(prompt),
            None => vec![],
        }
    }

    fn flush_text(&mut self) -> Vec<Output> {
        let text = std::mem::take(&mut self.text);
        text_line(&text).map(Output::Log).into_iter().collect()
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
        match (value.get("method"), value.get("id")) {
            (Some(method), Some(id)) => {
                self.on_server_request(method.as_str().unwrap_or_default(), id, &value)
            }
            (Some(method), None) => match method.as_str() {
                Some("session/update") => self.on_update(&value["params"]["update"]),
                _ => vec![],
            },
            (None, Some(id)) => match id.as_u64() {
                Some(id) => self.on_response(id, &value),
                None => vec![],
            },
            (None, None) => vec![],
        }
    }

    fn on_server_request(&mut self, method: &str, id: &Value, value: &Value) -> Vec<Output> {
        let reply = if method == "session/request_permission" {
            let options = value["params"]["options"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let allow = options
                .iter()
                .find(|o| matches!(o["kind"].as_str(), Some("allow_once" | "allow_always")));
            match allow.and_then(|o| o.get("optionId")) {
                Some(option) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"outcome": {"outcome": "selected", "optionId": option}},
                }),
                None => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"outcome": {"outcome": "cancelled"}},
                }),
            }
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": METHOD_NOT_FOUND, "message": format!("awrap does not handle {method}")},
            })
        };
        vec![Self::line(&reply)]
    }

    fn on_update(&mut self, update: &Value) -> Vec<Output> {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.text.push_str(text);
                }
                vec![]
            }
            "tool_call" => {
                let mut out = self.flush_text();
                let name = update["title"]
                    .as_str()
                    .or_else(|| update["kind"].as_str())
                    .unwrap_or("tool");
                out.push(Output::Log(super::tool_line(name, &update["rawInput"])));
                out
            }
            "tool_call_update" if update["status"] == "failed" => {
                let mut out = self.flush_text();
                let name = update["title"]
                    .as_str()
                    .or_else(|| update["toolCallId"].as_str())
                    .unwrap_or("tool");
                out.push(Output::Log(format!(
                    "[tool] {} failed",
                    super::short(name, super::TOOL_SUMMARY_CHARS)
                )));
                out
            }
            // Thought chunks and other updates do not interrupt a message.
            "agent_thought_chunk" | "tool_call_update" => vec![],
            _ => self.flush_text(),
        }
    }

    fn on_response(&mut self, id: u64, value: &Value) -> Vec<Output> {
        let error = value.get("error").map(|e| {
            e["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| e.to_string())
        });
        match self.phase.clone() {
            Phase::Initializing { id: want } if want == id => match error {
                Some(error) => vec![Output::Fatal(format!(
                    "{} initialize failed: {error}",
                    self.label
                ))],
                None => {
                    let (id, out) = self.request(
                        "session/new",
                        json!({"cwd": self.cwd, "mcpServers": self.mcp_servers}),
                    );
                    self.phase = Phase::CreatingSession { id };
                    vec![out]
                }
            },
            Phase::CreatingSession { id: want } if want == id => {
                let session = value["result"]["sessionId"].as_str().map(str::to_string);
                match (error, session) {
                    (Some(error), _) => {
                        vec![Output::Fatal(format!(
                            "{} session/new failed: {error}",
                            self.label
                        ))]
                    }
                    (None, None) => vec![Output::Fatal(format!(
                        "{} session/new returned no sessionId",
                        self.label
                    ))],
                    (None, Some(session)) => {
                        self.session_id = Some(session.clone());
                        let mut out = vec![
                            Output::Log(format!(
                                "[{}] session {session}, model {}",
                                self.label,
                                self.model.as_deref().unwrap_or("default")
                            )),
                            Output::Session(SessionInfo {
                                id: Some(session),
                                file: None,
                            }),
                        ];
                        out.extend(self.advance());
                        out
                    }
                }
            }
            Phase::Configuring { id: want, option } if want == id => match error {
                Some(error) => vec![Output::Fatal(format!(
                    "{} cannot set {option}: {error}",
                    self.label
                ))],
                None => self.advance(),
            },
            Phase::Prompting { id: want } if want == id => {
                self.phase = Phase::Idle;
                let mut out = self.flush_text();
                let stop = value["result"]["stopReason"].as_str();
                let error = error.or_else(|| match stop {
                    None | Some("end_turn") => None,
                    Some(reason) => Some(format!("turn stopped: {reason}")),
                });
                if let Some(error) = &error {
                    out.push(Output::Log(format!(
                        "awrap: {} turn ended with error: {error}",
                        self.label
                    )));
                }
                out.push(Output::TurnEnded { error });
                out
            }
            _ => vec![],
        }
    }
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
                Output::Send(bytes) => Some(serde_json::from_slice(bytes).unwrap()),
                _ => None,
            })
            .collect()
    }

    fn one(outputs: &[Output]) -> Value {
        let mut all = sent(outputs);
        assert_eq!(all.len(), 1, "{outputs:?}");
        all.remove(0)
    }

    fn result(id: u64, result: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap()
    }

    #[test]
    fn plan_runs_agy_and_generic_acp_over_stdio() {
        let fixture = Fixture::new(HostEnv::default());
        let plan = plan_agy(&["--sandbox".into()], &fixture.ctx(false));
        assert_eq!(plan.program, "agy");
        assert_eq!(
            plan.args_lossy(),
            [
                "acp",
                "--stdio",
                "--dangerously-skip-permissions",
                "--sandbox"
            ]
        );
        let host = HostEnv {
            agy_bin: Some("/mock/agy".into()),
            ..HostEnv::default()
        };
        let fixture = Fixture::new(host);
        assert_eq!(plan_agy(&[], &fixture.ctx(false)).program, "/mock/agy");

        let generic = plan_cmd("claude-agent-acp", &["--fast".into()], &fixture.ctx(false));
        assert_eq!(generic.program, "claude-agent-acp");
        assert_eq!(generic.args_lossy(), ["--fast"]);
    }

    #[test]
    fn handshake_is_sequential_and_passes_mcp_servers() {
        let servers = json!([{"name": "fs", "command": "npx", "args": [], "env": []}]);
        let mut codec = AcpCodec::new(
            "acp",
            Path::new("/w"),
            Some("m1"),
            Some(Effort::High),
            servers.clone(),
        );
        let init = one(&codec.start("hello"));
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["id"], 1);
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientInfo"]["name"], "awrap");
        // Nothing else is sent until initialize answers.
        assert!(codec.prompt("too early").is_empty());

        let new = one(&codec.on_line(&result(1, json!({"protocolVersion": 1}))));
        assert_eq!(new["method"], "session/new");
        assert_eq!(new["id"], 2);
        assert_eq!(new["params"]["cwd"], "/w");
        assert_eq!(new["params"]["mcpServers"], servers);

        let out = codec.on_line(&result(2, json!({"sessionId": "S"})));
        assert!(out.contains(&Output::Session(SessionInfo {
            id: Some("S".into()),
            file: None
        })));
        assert!(out.contains(&Output::Log("[acp] session S, model m1".into())));
        let model = one(&out);
        assert_eq!(model["method"], "session/set_config_option");
        assert_eq!(
            model["params"],
            json!({"sessionId": "S", "configId": "model", "value": "m1"})
        );

        let effort = one(&codec.on_line(&result(3, json!({}))));
        assert_eq!(effort["params"]["configId"], "thought_level");
        assert_eq!(effort["params"]["value"], "high");

        // The latest queued prompt goes out once configuration is done.
        let prompt = one(&codec.on_line(&result(4, json!({}))));
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "S");
        assert_eq!(prompt["params"]["prompt"][0]["text"], "too early");
    }

    fn ready(codec: &mut AcpCodec) -> u64 {
        codec.start("first");
        codec.on_line(&result(1, json!({})));
        let out = codec.on_line(&result(2, json!({"sessionId": "S"})));
        one(&out)["id"].as_u64().unwrap()
    }

    #[test]
    fn prompt_response_ends_turn_and_retry_prompts_again() {
        let mut codec = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        let id = ready(&mut codec);
        assert_eq!(id, 3);
        let out = codec.on_line(&result(3, json!({"stopReason": "end_turn"})));
        assert!(out.contains(&Output::TurnEnded { error: None }));
        let again = one(&codec.prompt("repair"));
        assert_eq!(again["id"], 4);
        assert_eq!(again["params"]["prompt"][0]["text"], "repair");
        let err = br#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603,"message":"boom"}}"#;
        let out = codec.on_line(err);
        assert!(out.contains(&Output::TurnEnded {
            error: Some("boom".into())
        }));
    }

    #[test]
    fn handshake_and_config_errors_are_fatal() {
        let mut codec = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        codec.start("x");
        let out = codec.on_line(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Authentication required"}}"#,
        );
        assert_eq!(
            out,
            vec![Output::Fatal(
                "agy initialize failed: Authentication required".into()
            )]
        );

        let mut codec = AcpCodec::new(
            "agy",
            Path::new("/w"),
            Some("m1"),
            Some(Effort::Xhigh),
            json!([]),
        );
        codec.start("x");
        codec.on_line(&result(1, json!({})));
        codec.on_line(&result(2, json!({"sessionId": "S"})));
        codec.on_line(&result(3, json!({})));
        let out = codec.on_line(
            br#"{"jsonrpc":"2.0","id":4,"error":{"code":-32602,"message":"not offered"}}"#,
        );
        assert_eq!(
            out,
            vec![Output::Fatal(
                "agy cannot set thought_level: not offered".into()
            )]
        );
    }

    #[test]
    fn permission_requests_pick_allow_or_cancel() {
        let mut codec = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        ready(&mut codec);
        let request = br#"{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"S","toolCall":{},"options":[{"optionId":"no","kind":"reject_once"},{"optionId":"yes","kind":"allow_once"},{"optionId":"always","kind":"allow_always"}]}}"#;
        let reply = one(&codec.on_line(request));
        assert_eq!(reply["id"], "p1");
        assert_eq!(
            reply["result"]["outcome"],
            json!({"outcome": "selected", "optionId": "yes"})
        );

        let request = br#"{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"options":[{"optionId":"no","kind":"reject_once"}]}}"#;
        let reply = one(&codec.on_line(request));
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["outcome"], json!({"outcome": "cancelled"}));

        let reply =
            one(&codec
                .on_line(br#"{"jsonrpc":"2.0","id":8,"method":"fs/read_text_file","params":{}}"#));
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn updates_become_short_progress_lines() {
        let mut codec = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        ready(&mut codec);
        let chunk = |t: &str| {
            serde_json::to_vec(&json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":t}}}})).unwrap()
        };
        assert!(codec.on_line(&chunk("I will ")).is_empty());
        assert!(codec.on_line(&chunk("write\nthe file.")).is_empty());
        let tool = br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Write out.txt","kind":"edit","status":"pending","rawInput":{"path":"out.txt"}}}}"#;
        let out = codec.on_line(tool);
        assert_eq!(
            out,
            vec![
                Output::Log("[text] I will write the file.".into()),
                Output::Log("[tool] Write out.txt out.txt".into()),
            ]
        );
        assert!(codec.on_line(&chunk("Done.")).is_empty());
        let out = codec.on_line(&result(3, json!({"stopReason": "end_turn"})));
        assert_eq!(out[0], Output::Log("[text] Done.".into()));
    }

    #[test]
    fn close_cancels_running_turn_and_closes_session() {
        let mut codec = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        ready(&mut codec);
        let out = sent(&codec.close());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["method"], "session/cancel");
        assert!(out[0].get("id").is_none());
        assert_eq!(out[1]["method"], "session/close");
        assert_eq!(out[1]["params"]["sessionId"], "S");

        let mut idle = AcpCodec::new("agy", Path::new("/w"), None, None, json!([]));
        ready(&mut idle);
        idle.on_line(&result(3, json!({"stopReason": "end_turn"})));
        let out = sent(&idle.close());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["method"], "session/close");
    }
}
