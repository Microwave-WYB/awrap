//! A minimal MCP server over stdio (newline-delimited JSON-RPC 2.0).
//!
//! It exposes two tools, `submit` and `budget_status`, and forwards each call
//! to the enclosing `awrap run` over its Unix socket.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::ModeKind;
use crate::protocol::{Request, Response, Submission, send_request};

/// MCP protocol versions this server speaks, newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The client's version when supported, otherwise the newest supported one.
pub fn negotiate_version(requested: Option<&str>) -> &'static str {
    SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .find(|v| Some(**v) == requested)
        .unwrap_or(&SUPPORTED_PROTOCOL_VERSIONS[0])
}

pub struct McpServer {
    socket: PathBuf,
    token: String,
    mode: ModeKind,
    cwd: PathBuf,
}

impl McpServer {
    pub fn new(socket: PathBuf, token: String, mode: ModeKind, cwd: PathBuf) -> Self {
        Self {
            socket,
            token,
            mode,
            cwd,
        }
    }

    /// Serve until stdin closes.
    pub fn serve<R: BufRead, W: Write>(&self, input: R, mut output: W) -> io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(&line) {
                let mut bytes = serde_json::to_vec(&reply).map_err(io::Error::other)?;
                bytes.push(b'\n');
                output.write_all(&bytes)?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// Handle one message; notifications produce no reply.
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                return Some(error_reply(
                    Value::Null,
                    -32700,
                    &format!("parse error: {err}"),
                ));
            }
        };
        let id = message.get("id").cloned();
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A response or something unknown; answer only if it has an id.
            return id.map(|id| error_reply(id, -32600, "invalid request"));
        };
        let id = id?;
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let version =
                    negotiate_version(params.get("protocolVersion").and_then(Value::as_str));
                result_reply(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "awrap", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": "Submit your work with the `submit` tool; check time and attempts with `budget_status`."
                    }),
                )
            }
            "ping" => result_reply(id, json!({})),
            "tools/list" => result_reply(id, json!({ "tools": self.tools() })),
            "tools/call" => self.call_tool(id, &params),
            other => error_reply(id, -32601, &format!("method not found: {other}")),
        })
    }

    fn tools(&self) -> Value {
        let submit_schema = match self.mode {
            ModeKind::Patch => json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string", "description": "Short description of the change." }
                },
                "additionalProperties": false
            }),
            ModeKind::Content => json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "The complete artifact text." },
                    "path": { "type": "string", "description": "Path of a file holding the artifact." }
                },
                "additionalProperties": false
            }),
        };
        json!([
            {
                "name": "submit",
                "description": "Submit your result to awrap. Every submission runs the acceptance gates. In content mode pass exactly one of `content` or `path`; in patch mode your working tree changes are submitted. A rejection shows the failing gate and its output.",
                "inputSchema": submit_schema
            },
            {
                "name": "budget_status",
                "description": "Show elapsed and remaining time and attempts, and whether the soft budget is used up.",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
            }
        ])
    }

    fn call_tool(&self, id: Value, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        let request = match name {
            "submit" => {
                let text = |key: &str| {
                    arguments
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                Request::Submit(Submission {
                    content: text("content"),
                    path: text("path").map(|p| absolutize(&self.cwd, Path::new(&p))),
                    summary: text("summary"),
                })
            }
            "budget_status" => Request::Status,
            other => return error_reply(id, -32602, &format!("unknown tool: {other}")),
        };
        match send_request(&self.socket, &self.token, request) {
            Ok(response) => {
                let mut result = json!({
                    "content": [{ "type": "text", "text": response.render() }],
                    "isError": !response.is_success(),
                });
                if let (Response::Status(status), Some(obj)) = (&response, result.as_object_mut()) {
                    if let Ok(value) = serde_json::to_value(status) {
                        obj.insert("structuredContent".into(), value);
                    }
                }
                result_reply(id, result)
            }
            Err(err) => result_reply(
                id,
                json!({
                    "content": [{ "type": "text", "text": format!("awrap is unreachable: {err}") }],
                    "isError": true,
                }),
            ),
        }
    }
}

pub fn absolutize(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn result_reply(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn server() -> McpServer {
        McpServer::new(
            "/nonexistent/awrap.sock".into(),
            "t".into(),
            ModeKind::Content,
            "/work".into(),
        )
    }

    #[test]
    fn initialize_and_list() {
        let server = server();
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
            .unwrap();
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#)
            .unwrap();
        assert_eq!(
            reply["result"]["protocolVersion"],
            SUPPORTED_PROTOCOL_VERSIONS[0]
        );
        assert_eq!(reply["result"]["serverInfo"]["name"], "awrap");
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#)
            .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["submit", "budget_status"]);
        assert_eq!(reply["id"], "a");
        assert!(tools[0]["inputSchema"]["properties"]["content"].is_object());
        let patch = McpServer::new("/x".into(), "t".into(), ModeKind::Patch, "/w".into());
        let reply = patch
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        let schema = &reply["result"]["tools"][0]["inputSchema"]["properties"];
        assert!(schema["summary"].is_object());
        assert!(schema["content"].is_null());
    }

    #[test]
    fn errors() {
        let server = server();
        let reply = server.handle_line("not json").unwrap();
        assert_eq!(reply["error"]["code"], -32700);
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#)
            .unwrap();
        assert_eq!(reply["error"]["code"], -32601);
        let reply = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope"}}"#,
            )
            .unwrap();
        assert_eq!(reply["error"]["code"], -32602);
        let reply = server
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"budget_status"}}"#)
            .unwrap();
        assert_eq!(reply["result"]["isError"], true);
    }

    #[test]
    fn serve_writes_one_line_per_request() {
        let server = server();
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let mut out = Vec::new();
        server.serve(input.as_bytes(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\"result\":{}"));
    }

    #[test]
    fn relative_paths_resolve_against_cwd() {
        assert_eq!(
            absolutize(Path::new("/w"), Path::new("a.txt")),
            PathBuf::from("/w/a.txt")
        );
        assert_eq!(
            absolutize(Path::new("/w"), Path::new("/b")),
            PathBuf::from("/b")
        );
    }
}
