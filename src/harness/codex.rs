//! OpenAI Codex app-server driver over stdio JSON-RPC.
//!
//! Launches `codex app-server` plus any trailing extra args.
//!
//! The handshake is strictly sequential: `initialize`, then (after its
//! response) the `initialized` notification and `thread/start` (carrying
//! `model`, `approvalPolicy`, `sandbox`, and optional `config` overrides for
//! `model_reasoning_effort` and `mcp_servers`), then `turn/start`.
//! `turn/completed` ends a turn. A soft timeout sends `turn/steer` (race
//! failures are logged and ignored); a failed gate sends another `turn/start`
//! on the same thread.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{LaunchContext, LaunchPlan, Output, SessionInfo, base_env, base_env_remove, text_line};
use crate::config::Effort;

/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

pub fn plan(extra_args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    let mut args: Vec<std::ffi::OsString> = vec!["app-server".into()];
    args.extend(extra_args.iter().map(Into::into));
    LaunchPlan {
        program: ctx.host.codex_bin.clone().unwrap_or_else(|| "codex".into()),
        args,
        env: base_env(ctx),
        env_remove: base_env_remove(),
        cwd: ctx.cwd.to_path_buf(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Initializing { id: u64 },
    StartingThread { id: u64 },
    Ready,
    Closed,
}

/// Encoder and decoder for the `codex app-server` protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexCodec {
    cwd: String,
    model: Option<String>,
    effort: Option<Effort>,
    /// Pre-rendered `config.mcp_servers` object, or `Null` when omitted/empty.
    mcp_servers: Value,
    phase: Phase,
    next_id: u64,
    thread_id: Option<String>,
    turn_start_id: Option<u64>,
    active_turn_id: Option<String>,
    turn_active: bool,
    steer_ids: BTreeSet<u64>,
    logged_items: BTreeSet<String>,
    queued_prompt: Option<String>,
    pending_steer: Option<String>,
}

impl CodexCodec {
    pub fn new(
        cwd: &Path,
        model: Option<&str>,
        effort: Option<Effort>,
        mcp_servers: Value,
    ) -> Self {
        Self {
            cwd: cwd.to_string_lossy().into_owned(),
            model: model.map(str::to_string),
            effort,
            mcp_servers,
            phase: Phase::Initializing { id: 0 },
            next_id: 1,
            thread_id: None,
            turn_start_id: None,
            active_turn_id: None,
            turn_active: false,
            steer_ids: BTreeSet::new(),
            logged_items: BTreeSet::new(),
            queued_prompt: None,
            pending_steer: None,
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
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        (id, Self::line(&message))
    }

    fn thread_start_params(&self) -> Value {
        let mut params = Map::new();
        params.insert("cwd".into(), Value::String(self.cwd.clone()));
        params.insert("approvalPolicy".into(), Value::String("never".into()));
        params.insert("sandbox".into(), Value::String("danger-full-access".into()));
        if let Some(model) = &self.model {
            params.insert("model".into(), Value::String(model.clone()));
        }
        let mut config = Map::new();
        if let Some(effort) = self.effort {
            config.insert(
                "model_reasoning_effort".into(),
                Value::String(effort.as_str().into()),
            );
        }
        if let Some(obj) = self.mcp_servers.as_object()
            && !obj.is_empty()
        {
            config.insert("mcp_servers".into(), self.mcp_servers.clone());
        }
        if !config.is_empty() {
            params.insert("config".into(), Value::Object(config));
        }
        Value::Object(params)
    }

    fn send_turn_start(&mut self, text: &str) -> Vec<Output> {
        let thread_id = self.thread_id.clone().unwrap_or_default();
        let (id, out) = self.request(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": text }],
                "cwd": self.cwd,
                "approvalPolicy": "never",
                "sandboxPolicy": { "type": "dangerFullAccess" },
            }),
        );
        self.turn_start_id = Some(id);
        self.active_turn_id = None;
        self.turn_active = true;
        self.logged_items.clear();
        vec![out]
    }

    fn send_steer(&mut self, thread_id: String, turn_id: String, text: String) -> Vec<Output> {
        let (id, out) = self.request(
            "turn/steer",
            json!({
                "threadId": thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            }),
        );
        self.steer_ids.insert(id);
        vec![
            out,
            Output::Log("awrap: soft timeout reached; steering the agent to wrap up".into()),
        ]
    }

    fn set_active_turn_id(&mut self, turn_id: &str) -> Vec<Output> {
        if !self.turn_active || turn_id.is_empty() {
            return vec![];
        }
        self.active_turn_id = Some(turn_id.to_string());
        if let (Some(text), Some(thread_id)) = (self.pending_steer.take(), self.thread_id.clone()) {
            self.send_steer(thread_id, turn_id.to_string(), text)
        } else {
            vec![]
        }
    }

    fn end_turn(&mut self, error: Option<String>) -> Vec<Output> {
        if !self.turn_active {
            return vec![];
        }
        self.turn_active = false;
        self.turn_start_id = None;
        self.active_turn_id = None;
        self.pending_steer = None;
        self.logged_items.clear();
        vec![Output::TurnEnded { error }]
    }

    pub fn start(&mut self, prompt: &str) -> Vec<Output> {
        self.queued_prompt = Some(prompt.to_string());
        let (id, out) = self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "awrap",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        );
        self.phase = Phase::Initializing { id };
        vec![out]
    }

    pub fn prompt(&mut self, text: &str) -> Vec<Output> {
        if self.phase != Phase::Ready {
            self.queued_prompt = Some(text.to_string());
            return vec![];
        }
        self.send_turn_start(text)
    }

    pub fn steer(&mut self, text: &str) -> Vec<Output> {
        if self.phase == Phase::Closed {
            return vec![];
        }
        if self.turn_active
            && let (Some(thread_id), Some(turn_id)) =
                (self.thread_id.clone(), self.active_turn_id.clone())
        {
            return self.send_steer(thread_id, turn_id, text.to_string());
        }
        if self.turn_active
            || matches!(
                self.phase,
                Phase::Initializing { .. } | Phase::StartingThread { .. }
            )
        {
            self.pending_steer = Some(text.to_string());
        }
        vec![]
    }

    pub fn close(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        if let (Some(thread_id), Some(turn_id)) =
            (self.thread_id.clone(), self.active_turn_id.clone())
        {
            let (_, req) = self.request(
                "turn/interrupt",
                json!({ "threadId": thread_id, "turnId": turn_id }),
            );
            out.push(req);
        }
        self.phase = Phase::Closed;
        self.turn_active = false;
        self.turn_start_id = None;
        self.active_turn_id = None;
        self.pending_steer = None;
        out
    }

    pub fn on_line(&mut self, line: &[u8]) -> Vec<Output> {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            let text = String::from_utf8_lossy(line);
            return match text.trim() {
                "" => vec![],
                text => vec![Output::Log(format!("[codex] {}", super::short(text, 400)))],
            };
        };
        let method = value.get("method").and_then(Value::as_str);
        let id = value.get("id").filter(|v| !v.is_null());
        match (method, id) {
            (Some(method), Some(id)) => self.on_server_request(method, id),
            (Some(method), None) => self.on_notification(method, &value["params"]),
            (None, Some(id)) => match id.as_u64() {
                Some(id) => self.on_response(id, &value),
                None => vec![],
            },
            (None, None) => vec![],
        }
    }

    fn on_server_request(&self, method: &str, id: &Value) -> Vec<Output> {
        vec![Self::line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": METHOD_NOT_FOUND,
                "message": format!("unsupported in unattended mode: {method}"),
            },
        }))]
    }

    fn on_notification(&mut self, method: &str, params: &Value) -> Vec<Output> {
        if matches!(
            method,
            "turn/started" | "turn/completed" | "item/started" | "item/completed" | "error"
        ) && let (Some(want), Some(got)) =
            (self.thread_id.as_deref(), params["threadId"].as_str())
            && got != want
        {
            return vec![];
        }
        match method {
            "turn/started" => params["turn"]["id"]
                .as_str()
                .map(|id| self.set_active_turn_id(id))
                .unwrap_or_default(),
            "turn/completed" => {
                if !self.turn_active {
                    return vec![];
                }
                let turn = &params["turn"];
                let error = match turn["status"].as_str() {
                    Some("completed") => None,
                    Some("failed") => Some(extract_error(&turn["error"], "turn failed")),
                    Some("interrupted") => Some(extract_error(&turn["error"], "turn interrupted")),
                    Some(other) => Some(format!("turn ended with status: {other}")),
                    None => turn
                        .get("error")
                        .filter(|e| !e.is_null())
                        .map(|e| extract_error(e, "turn failed")),
                };
                self.end_turn(error)
            }
            "item/started" => self.log_item(&params["item"], false),
            "item/completed" => self.log_item(&params["item"], true),
            "error" => {
                let message = params["error"]["message"].as_str().unwrap_or_default();
                if message.trim().is_empty() {
                    vec![]
                } else {
                    vec![Output::Log(format!(
                        "[codex] error: {}",
                        super::short(message, 200)
                    ))]
                }
            }
            _ => vec![],
        }
    }

    fn log_item(&mut self, item: &Value, completed: bool) -> Vec<Output> {
        let kind = item["type"].as_str().unwrap_or_default();
        if kind == "agentMessage" {
            if !completed {
                return vec![];
            }
            return item["text"]
                .as_str()
                .and_then(text_line)
                .map(Output::Log)
                .into_iter()
                .collect();
        }
        let line = match kind {
            "commandExecution" => super::tool_line("shell", &item["command"]),
            "fileChange" => {
                let paths = item["changes"]
                    .as_array()
                    .map(|changes| {
                        changes
                            .iter()
                            .filter_map(|c| c["path"].as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                if !completed && paths.is_empty() {
                    return vec![];
                }
                super::tool_line("edit", &Value::String(paths))
            }
            "mcpToolCall" => {
                let server = item["server"].as_str().unwrap_or_default();
                let tool = item["tool"].as_str().unwrap_or("tool");
                let name = if server.is_empty() {
                    tool.to_string()
                } else {
                    format!("{server}.{tool}")
                };
                super::tool_line(&name, &item["arguments"])
            }
            "dynamicToolCall" => {
                let tool = item["tool"].as_str().unwrap_or("tool");
                super::tool_line(tool, &item["arguments"])
            }
            "webSearch" => super::tool_line("web_search", &item["query"]),
            _ => return vec![],
        };
        if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty())
            && !self.logged_items.insert(id.to_string())
        {
            return vec![];
        }
        vec![Output::Log(line)]
    }

    fn on_response(&mut self, id: u64, value: &Value) -> Vec<Output> {
        let error = value
            .get("error")
            .filter(|e| !e.is_null())
            .map(|e| extract_error(e, "request failed"));
        match self.phase.clone() {
            Phase::Initializing { id: want } if want == id => match error {
                Some(error) => vec![Output::Fatal(format!("codex initialize failed: {error}"))],
                None => {
                    let initialized = Self::line(&json!({
                        "jsonrpc": "2.0",
                        "method": "initialized",
                        "params": {},
                    }));
                    let params = self.thread_start_params();
                    let (start_id, start_req) = self.request("thread/start", params);
                    self.phase = Phase::StartingThread { id: start_id };
                    vec![initialized, start_req]
                }
            },
            Phase::StartingThread { id: want } if want == id => {
                let thread = &value["result"]["thread"];
                let thread_id = thread["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                match (error, thread_id) {
                    (Some(error), _) => {
                        vec![Output::Fatal(format!("codex thread/start failed: {error}"))]
                    }
                    (None, None) => {
                        vec![Output::Fatal(
                            "codex thread/start returned no thread id".into(),
                        )]
                    }
                    (None, Some(thread_id)) => {
                        let session_file = thread["path"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let effective_model = value["result"]["model"]
                            .as_str()
                            .or_else(|| thread["model"].as_str())
                            .or(self.model.as_deref())
                            .unwrap_or("default");
                        self.thread_id = Some(thread_id.clone());
                        self.phase = Phase::Ready;
                        let mut out = vec![
                            Output::Log(format!(
                                "[codex] session {thread_id}, model {effective_model}"
                            )),
                            Output::Session(SessionInfo {
                                id: Some(thread_id),
                                file: session_file,
                            }),
                        ];
                        if let Some(prompt) = self.queued_prompt.take() {
                            out.extend(self.send_turn_start(&prompt));
                        }
                        out
                    }
                }
            }
            _ => {
                if self.turn_start_id == Some(id) {
                    self.turn_start_id = None;
                    return match error {
                        Some(error) => {
                            let mut out =
                                vec![Output::Log(format!("awrap: turn/start rejected: {error}"))];
                            out.extend(self.end_turn(Some(error)));
                            out
                        }
                        None => value["result"]["turn"]["id"]
                            .as_str()
                            .map(|turn_id| self.set_active_turn_id(turn_id))
                            .unwrap_or_default(),
                    };
                }
                if self.steer_ids.remove(&id)
                    && let Some(error) = error
                {
                    return vec![Output::Log(format!(
                        "awrap: codex turn/steer ignored: {}",
                        super::short(&error, 200)
                    ))];
                }
                vec![]
            }
        }
    }
}

fn extract_error(value: &Value, fallback: &str) -> String {
    if let Some(msg) = value["message"].as_str().filter(|s| !s.trim().is_empty()) {
        return msg.to_string();
    }
    if let Some(msg) = value.as_str().filter(|s| !s.trim().is_empty()) {
        return msg.to_string();
    }
    if !value.is_null() && value.is_object() {
        return value.to_string();
    }
    fallback.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::Fixture;
    use super::*;
    use crate::mcp::McpConfig;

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

    fn result(id: u64, result: Value) -> Vec<u8> {
        // Codex app-server responses omit `"jsonrpc": "2.0"`.
        serde_json::to_vec(&json!({ "id": id, "result": result })).unwrap()
    }

    fn started(codec: &mut CodexCodec, prompt: &str) -> u64 {
        codec.start(prompt);
        codec.on_line(&result(1, json!({ "userAgent": "codex/0.180.0" })));
        let out = codec.on_line(&result(
            2,
            json!({
                "model": "gpt-test",
                "thread": { "id": "thr-1", "path": "/sessions/thr-1.jsonl" },
            }),
        ));
        sent(&out)[0]["id"].as_u64().unwrap()
    }

    #[test]
    fn plan_uses_minimal_app_server_args_and_env_override() {
        let fixture = Fixture::new(HostEnv::default());
        let plan = plan(&["-c".into(), "model=foo".into()], &fixture.ctx(false));
        assert_eq!(plan.program, "codex");
        assert_eq!(plan.args_lossy(), ["app-server", "-c", "model=foo"]);

        let host = HostEnv {
            codex_bin: Some("/opt/codex".into()),
            ..HostEnv::default()
        };
        let fixture = Fixture::new(host);
        assert_eq!(plan_with(&fixture, true).program, "/opt/codex");
    }

    fn plan_with(fixture: &Fixture, patch: bool) -> LaunchPlan {
        plan(&[], &fixture.ctx(patch))
    }

    #[test]
    fn handshake_sequence_config_and_session_extraction() {
        let mcp = McpConfig::parse(
            r#"{"mcpServers":{"fs":{"command":"echo","args":["hi"],"env":{"A":"1"},"cwd":"/tmp"},"docs":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer k"}}}}"#,
        )
        .unwrap();
        let mut codec = CodexCodec::new(
            Path::new("/work/repo"),
            Some("gpt-test"),
            Some(Effort::Low),
            mcp.to_codex_config_json(300),
        );
        let start_out = sent(&codec.start("hello"));
        assert_eq!(start_out.len(), 1);
        assert_eq!(start_out[0]["id"], 1);
        assert_eq!(start_out[0]["method"], "initialize");
        assert_eq!(start_out[0]["params"]["clientInfo"]["name"], "awrap");
        assert!(codec.prompt("updated").is_empty());

        let after_init = sent(&codec.on_line(&result(1, json!({ "userAgent": "codex/0.180.0" }))));
        assert_eq!(after_init.len(), 2);
        assert_eq!(after_init[0]["method"], "initialized");
        assert!(after_init[0].get("id").is_none());
        assert_eq!(after_init[1]["id"], 2);
        assert_eq!(after_init[1]["method"], "thread/start");
        let params = &after_init[1]["params"];
        assert_eq!(params["cwd"], "/work/repo");
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["sandbox"], "danger-full-access");
        assert_eq!(params["model"], "gpt-test");
        assert_eq!(params["config"]["model_reasoning_effort"], "low");
        assert!(params["config"].get("sandbox_workspace_write").is_none());
        assert_eq!(
            params["config"]["mcp_servers"]["fs"],
            json!({"command": "echo", "args": ["hi"], "env": {"A": "1"}, "cwd": "/tmp", "tool_timeout_sec": 300})
        );
        assert_eq!(
            params["config"]["mcp_servers"]["docs"],
            json!({"url": "https://example.com/mcp", "http_headers": {"Authorization": "Bearer k"}, "tool_timeout_sec": 300})
        );

        let after_thread = codec.on_line(&result(
            2,
            json!({
                "model": "gpt-resolved",
                "thread": { "id": "thr-42", "path": "/s/thr-42.jsonl" },
            }),
        ));
        assert!(after_thread.contains(&Output::Session(SessionInfo {
            id: Some("thr-42".into()),
            file: Some("/s/thr-42.jsonl".into()),
        })));
        assert!(after_thread.contains(&Output::Log(
            "[codex] session thr-42, model gpt-resolved".into()
        )));
        let turn_req = &sent(&after_thread)[0];
        assert_eq!(turn_req["id"], 3);
        assert_eq!(turn_req["method"], "turn/start");
        assert_eq!(turn_req["params"]["threadId"], "thr-42");
        assert_eq!(turn_req["params"]["input"][0]["text"], "updated");
        assert_eq!(
            turn_req["params"]["sandboxPolicy"],
            json!({"type": "dangerFullAccess"})
        );
    }

    #[test]
    fn steer_succeeds_and_ignores_race_error() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        let turn_start_id = started(&mut codec, "go");
        assert_eq!(turn_start_id, 3);

        // Steer before turn/id arrives is queued and flushed on turn/started.
        assert!(codec.steer("[SOFT BUDGET] wrap up").is_empty());
        let out = codec.on_line(
            &serde_json::to_vec(&json!({
                "method": "turn/started",
                "params": { "threadId": "thr-1", "turn": { "id": "t-1", "status": "inProgress" } },
            }))
            .unwrap(),
        );
        let reqs = sent(&out);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["method"], "turn/steer");
        assert_eq!(reqs[0]["params"]["threadId"], "thr-1");
        assert_eq!(reqs[0]["params"]["expectedTurnId"], "t-1");
        assert_eq!(
            reqs[0]["params"]["input"][0]["text"],
            "[SOFT BUDGET] wrap up"
        );
        let steer_id = reqs[0]["id"].as_u64().unwrap();

        // Race failure on turn/steer is logged and never fails the turn or run.
        let err_out = codec.on_line(
            &serde_json::to_vec(&json!({
                "id": steer_id,
                "error": { "code": -32000, "message": "expectedTurnId mismatch" },
            }))
            .unwrap(),
        );
        assert_eq!(
            err_out,
            vec![Output::Log(
                "awrap: codex turn/steer ignored: expectedTurnId mismatch".into()
            )]
        );

        // Successful steer response is silent.
        let out2 = codec.steer("second");
        let steer_id2 = sent(&out2)[0]["id"].as_u64().unwrap();
        assert!(
            codec
                .on_line(&result(steer_id2, json!({ "turnId": "t-1" })))
                .is_empty()
        );
    }

    #[test]
    fn turn_completed_handles_completed_failed_and_interrupted() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut codec, "first");
        let done = |status: &str, err: Value| {
            serde_json::to_vec(&json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thr-1",
                    "turn": { "id": "t-1", "status": status, "error": err },
                },
            }))
            .unwrap()
        };

        assert_eq!(
            codec.on_line(&done("completed", Value::Null)),
            vec![Output::TurnEnded { error: None }]
        );
        // Duplicate turn/completed is ignored.
        assert!(codec.on_line(&done("completed", Value::Null)).is_empty());

        let repair = sent(&codec.prompt("fix it"));
        assert_eq!(repair[0]["method"], "turn/start");
        assert_eq!(repair[0]["params"]["threadId"], "thr-1");
        assert_eq!(
            codec.on_line(&done("failed", json!({ "message": "rate limit" }))),
            vec![Output::TurnEnded {
                error: Some("rate limit".into())
            }]
        );

        codec.prompt("retry");
        assert_eq!(
            codec.on_line(&done("interrupted", Value::Null)),
            vec![Output::TurnEnded {
                error: Some("turn interrupted".into())
            }]
        );
    }

    #[test]
    fn server_requests_return_method_not_found() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut codec, "go");
        let req = br#"{"id":"req-9","method":"item/commandExecution/requestApproval","params":{}}"#;
        let reply = sent(&codec.on_line(req));
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[0]["id"], "req-9");
        assert_eq!(reply[0]["error"]["code"], METHOD_NOT_FOUND);
        assert!(
            reply[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unsupported in unattended mode")
        );
    }

    #[test]
    fn renders_tool_and_text_logs_without_deltas_or_duplicates() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut codec, "go");

        // Deltas remain silent.
        assert!(
            codec
                .on_line(br#"{"method":"item/agentMessage/delta","params":{"delta":"hi"}}"#)
                .is_empty()
        );

        let cmd_item = json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "i1", "type": "commandExecution", "command": "ls -la\n  src" },
            },
        });
        assert_eq!(
            logs(&codec.on_line(&serde_json::to_vec(&cmd_item).unwrap())),
            ["[tool] shell ls -la src"]
        );
        // Same item id in item/completed is not logged twice.
        let cmd_done = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "i1", "type": "commandExecution", "command": "ls -la\n  src" },
            },
        });
        assert!(
            codec
                .on_line(&serde_json::to_vec(&cmd_done).unwrap())
                .is_empty()
        );

        let file_item = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "i2", "type": "fileChange", "changes": [{ "path": "a.rs" }, { "path": "b.rs" }] },
            },
        });
        assert_eq!(
            logs(&codec.on_line(&serde_json::to_vec(&file_item).unwrap())),
            ["[tool] edit a.rs, b.rs"]
        );

        let mcp_item = json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "i3", "type": "mcpToolCall", "server": "fs", "tool": "read", "arguments": { "path": "x" } },
            },
        });
        assert_eq!(
            logs(&codec.on_line(&serde_json::to_vec(&mcp_item).unwrap())),
            ["[tool] fs.read x"]
        );

        let msg_done = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "m1", "type": "agentMessage", "text": "Done.\nAll good." },
            },
        });
        assert_eq!(
            logs(&codec.on_line(&serde_json::to_vec(&msg_done).unwrap())),
            ["[text] Done. All good."]
        );
        assert_eq!(
            logs(&codec.on_line(b"plain stderr-ish")),
            ["[codex] plain stderr-ish"]
        );
    }

    #[test]
    fn close_interrupts_active_turn_only() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        let id = started(&mut codec, "go");
        codec.on_line(&result(id, json!({ "turn": { "id": "turn-active" } })));
        let reqs = sent(&codec.close());
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["method"], "turn/interrupt");
        assert_eq!(
            reqs[0]["params"],
            json!({ "threadId": "thr-1", "turnId": "turn-active" })
        );

        let mut idle = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut idle, "go");
        idle.on_line(
            br#"{"method":"turn/completed","params":{"threadId":"thr-1","turn":{"id":"t1","status":"completed"}}}"#,
        );
        assert!(idle.close().is_empty());
    }

    #[test]
    fn handshake_errors_and_missing_thread_id_are_fatal() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        codec.start("go");
        let out = codec.on_line(br#"{"id":1,"error":{"code":-32000,"message":"auth required"}}"#);
        assert_eq!(
            out,
            vec![Output::Fatal(
                "codex initialize failed: auth required".into()
            )]
        );

        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        codec.start("go");
        codec.on_line(&result(1, json!({})));
        let out = codec.on_line(br#"{"id":2,"error":{"code":-32600,"message":"bad config"}}"#);
        assert_eq!(
            out,
            vec![Output::Fatal(
                "codex thread/start failed: bad config".into()
            )]
        );

        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        codec.start("go");
        codec.on_line(&result(1, json!({})));
        let out = codec.on_line(&result(2, json!({ "thread": {} })));
        assert_eq!(
            out,
            vec![Output::Fatal(
                "codex thread/start returned no thread id".into()
            )]
        );
    }

    #[test]
    fn soft_timeout_during_handshake_queues_steer_until_turn_id() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        codec.start("go");
        assert!(codec.steer("[SOFT BUDGET] init").is_empty());
        let after_init = codec.on_line(&result(1, json!({})));
        assert!(
            sent(&after_init)
                .iter()
                .all(|m| m["method"] != "turn/steer")
        );

        assert!(codec.steer("[SOFT BUDGET] starting").is_empty());
        let after_thread = codec.on_line(&result(
            2,
            json!({ "model": "m", "thread": { "id": "thr-1" } }),
        ));
        assert!(
            sent(&after_thread)
                .iter()
                .all(|m| m["method"] != "turn/steer")
        );

        let after_turn_start = codec.on_line(&result(3, json!({ "turn": { "id": "t-99" } })));
        let steers = sent(&after_turn_start);
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0]["method"], "turn/steer");
        assert_eq!(steers[0]["params"]["threadId"], "thr-1");
        assert_eq!(steers[0]["params"]["expectedTurnId"], "t-99");
        assert_eq!(
            steers[0]["params"]["input"][0]["text"],
            "[SOFT BUDGET] starting"
        );

        // Subsequent turn/started notification with the same id does not re-send steer.
        let dup = codec.on_line(
            &serde_json::to_vec(&json!({
                "method": "turn/started",
                "params": { "threadId": "thr-1", "turn": { "id": "t-99" } },
            }))
            .unwrap(),
        );
        assert!(dup.is_empty());
    }

    #[test]
    fn turn_start_error_ends_turn_with_error() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        let turn_start_id = started(&mut codec, "go");
        let out = codec.on_line(
            &serde_json::to_vec(&json!({
                "id": turn_start_id,
                "error": { "code": -32000, "message": "model unavailable" },
            }))
            .unwrap(),
        );
        assert!(out.contains(&Output::TurnEnded {
            error: Some("model unavailable".into()),
        }));
    }

    #[test]
    fn mismatched_thread_id_notifications_are_ignored() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut codec, "go");
        for notif in [
            json!({
                "method": "turn/started",
                "params": { "threadId": "other", "turn": { "id": "t-other" } },
            }),
            json!({
                "method": "turn/completed",
                "params": { "threadId": "other", "turn": { "id": "t-other", "status": "failed", "error": { "message": "wrong" } } },
            }),
            json!({
                "method": "item/started",
                "params": { "threadId": "other", "item": { "id": "x1", "type": "commandExecution", "command": "ls" } },
            }),
            json!({
                "method": "item/completed",
                "params": { "threadId": "other", "item": { "id": "m1", "type": "agentMessage", "text": "wrong thread" } },
            }),
            json!({
                "method": "error",
                "params": { "threadId": "other", "error": { "message": "wrong thread err" } },
            }),
        ] {
            assert!(
                codec
                    .on_line(&serde_json::to_vec(&notif).unwrap())
                    .is_empty(),
                "expected notification to be ignored: {notif}"
            );
        }
    }

    #[test]
    fn explicit_null_error_is_not_treated_as_failure() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        codec.start("go");
        let after_init = codec.on_line(br#"{"id":1,"result":{},"error":null}"#);
        assert!(
            sent(&after_init)
                .iter()
                .any(|m| m["method"] == "thread/start")
        );
    }

    #[test]
    fn empty_file_change_on_started_does_not_suppress_completed_paths() {
        let mut codec = CodexCodec::new(Path::new("/w"), None, None, Value::Null);
        started(&mut codec, "go");
        let start_ev = json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "fc-1", "type": "fileChange", "changes": [] },
            },
        });
        assert!(
            codec
                .on_line(&serde_json::to_vec(&start_ev).unwrap())
                .is_empty()
        );
        let done_ev = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-1",
                "item": { "id": "fc-1", "type": "fileChange", "changes": [{ "path": "src/lib.rs" }] },
            },
        });
        assert_eq!(
            logs(&codec.on_line(&serde_json::to_vec(&done_ev).unwrap())),
            ["[tool] edit src/lib.rs"]
        );
    }
}
