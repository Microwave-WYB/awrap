//! Optional MCP server configuration, injected on demand via `--mcp-config`.
//!
//! When `--mcp-config` is omitted, awrap creates no temporary agent directory
//! and passes no MCP configuration. When provided, the standard
//! `{"mcpServers": { ... }}` JSON is validated once at the edge and rendered
//! for the selected harness:
//!
//! - ACP (`agy` / `acp`): `session/new.params.mcpServers` array.
//! - `codex`: `thread/start.params.config.mcp_servers` map.
//! - `pi`: a temporary `--agent-dir` inside `<run_dir>/pi-agent` with
//!   `auth.json` and `models.json` symlinked from the host's pi agent dir
//!   (never `settings.json`) and a generated `mcp.json`.

use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config::ConfigError;

/// Default minimum per-request MCP timeout in seconds for `pi` and `codex`.
const MIN_MCP_TIMEOUT_SECS: u64 = 60;

/// One MCP server entry from `--mcp-config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServer {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// Validated MCP configuration loaded from `--mcp-config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServer>,
}

/// Path to the validated config file paired with its parsed contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSpec {
    pub path: PathBuf,
    pub config: McpConfig,
}

impl McpConfig {
    /// Read and validate an MCP config JSON file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text).map_err(|msg| {
            ConfigError::Invalid(format!("invalid --mcp-config {}: {msg}", path.display()))
        })
    }

    /// Parse and validate an MCP config JSON string.
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        let Some(root) = value.as_object() else {
            return Err("expected a JSON object".into());
        };
        let Some(servers_obj) = root.get("mcpServers").and_then(Value::as_object) else {
            return Err("missing `mcpServers` object".into());
        };
        let mut servers = BTreeMap::new();
        for (name, entry) in servers_obj {
            if name.trim().is_empty() {
                return Err("server name must not be empty".into());
            }
            let server = parse_server(name, entry)?;
            servers.insert(name.clone(), server);
        }
        Ok(Self { servers })
    }

    /// Render entries as ACP `session/new.params.mcpServers`.
    pub fn to_acp_json(&self) -> Value {
        let list: Vec<Value> = self
            .servers
            .iter()
            .map(|(name, server)| match server {
                McpServer::Stdio {
                    command, args, env, ..
                } => {
                    let env_list: Vec<Value> = env
                        .iter()
                        .map(|(k, v)| json!({"name": k, "value": v}))
                        .collect();
                    json!({
                        "name": name,
                        "command": command,
                        "args": args,
                        "env": env_list,
                    })
                }
                McpServer::Http { url, headers } => {
                    let header_list: Vec<Value> = headers
                        .iter()
                        .map(|(k, v)| json!({"name": k, "value": v}))
                        .collect();
                    json!({
                        "type": "http",
                        "name": name,
                        "url": url,
                        "headers": header_list,
                    })
                }
            })
            .collect();
        Value::Array(list)
    }

    /// Render entries as Codex `thread/start.params.config.mcp_servers`, with
    /// `tool_timeout_sec: max(hard_timeout_secs, 60)` on every server.
    pub fn to_codex_config_json(&self, hard_timeout_secs: u64) -> Value {
        let timeout = hard_timeout_secs.max(MIN_MCP_TIMEOUT_SECS);
        let mut out = Map::new();
        for (name, server) in &self.servers {
            let mut obj = Map::new();
            match server {
                McpServer::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    obj.insert("command".into(), Value::String(command.clone()));
                    if !args.is_empty() {
                        obj.insert(
                            "args".into(),
                            Value::Array(args.iter().cloned().map(Value::String).collect()),
                        );
                    }
                    if !env.is_empty() {
                        obj.insert(
                            "env".into(),
                            Value::Object(
                                env.iter()
                                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                                    .collect(),
                            ),
                        );
                    }
                    if let Some(cwd) = cwd {
                        obj.insert("cwd".into(), Value::String(cwd.clone()));
                    }
                }
                McpServer::Http { url, headers } => {
                    obj.insert("url".into(), Value::String(url.clone()));
                    if !headers.is_empty() {
                        obj.insert(
                            "http_headers".into(),
                            Value::Object(
                                headers
                                    .iter()
                                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                                    .collect(),
                            ),
                        );
                    }
                }
            }
            obj.insert("tool_timeout_sec".into(), Value::from(timeout));
            out.insert(name.clone(), Value::Object(obj));
        }
        Value::Object(out)
    }

    /// Render a `pi` `mcp.json` document with `exposure: "direct"` and
    /// `timeout: max(hard_timeout_secs, 60)` on every server.
    pub fn to_pi_mcp_json(&self, hard_timeout_secs: u64) -> Value {
        let timeout = hard_timeout_secs.max(MIN_MCP_TIMEOUT_SECS);
        let mut out = Map::new();
        for (name, server) in &self.servers {
            let mut obj = Map::new();
            match server {
                McpServer::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    obj.insert("command".into(), Value::String(command.clone()));
                    if !args.is_empty() {
                        obj.insert(
                            "args".into(),
                            Value::Array(args.iter().cloned().map(Value::String).collect()),
                        );
                    }
                    if !env.is_empty() {
                        obj.insert(
                            "env".into(),
                            Value::Object(
                                env.iter()
                                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                                    .collect(),
                            ),
                        );
                    }
                    if let Some(cwd) = cwd {
                        obj.insert("cwd".into(), Value::String(cwd.clone()));
                    }
                }
                McpServer::Http { url, headers } => {
                    obj.insert("url".into(), Value::String(url.clone()));
                    if !headers.is_empty() {
                        obj.insert(
                            "headers".into(),
                            Value::Object(
                                headers
                                    .iter()
                                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                                    .collect(),
                            ),
                        );
                    }
                }
            }
            obj.insert("exposure".into(), Value::String("direct".into()));
            obj.insert("timeout".into(), Value::from(timeout));
            out.insert(name.clone(), Value::Object(obj));
        }
        json!({ "mcpServers": out })
    }
}

fn parse_string_map(
    server_name: &str,
    field: &str,
    value: Option<&Value>,
) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let Some(obj) = value.as_object() else {
        return Err(format!(
            "server `{server_name}` field `{field}` must be an object"
        ));
    };
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        let Some(s) = v.as_str() else {
            return Err(format!(
                "server `{server_name}` field `{field}.{k}` must be a string"
            ));
        };
        map.insert(k.clone(), s.to_string());
    }
    Ok(map)
}

fn parse_server(name: &str, entry: &Value) -> Result<McpServer, String> {
    let Some(obj) = entry.as_object() else {
        return Err(format!("server `{name}` must be an object"));
    };
    let kind = match obj.get("type") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| format!("server `{name}` field `type` must be a string"))?,
        ),
    };
    let command = obj.get("command").and_then(Value::as_str);
    let url = obj.get("url").and_then(Value::as_str);

    if obj.contains_key("command") && command.is_none() {
        return Err(format!("server `{name}` field `command` must be a string"));
    }
    if obj.contains_key("url") && url.is_none() {
        return Err(format!("server `{name}` field `url` must be a string"));
    }

    match (command, url) {
        (Some(_), Some(_)) => Err(format!(
            "server `{name}` cannot set both `command` and `url`"
        )),
        (None, None) => Err(format!(
            "server `{name}` must set either `command` or `url`"
        )),
        (Some(command), None) => {
            if command.trim().is_empty() {
                return Err(format!("server `{name}` field `command` must not be empty"));
            }
            if let Some(t) = kind
                && t != "stdio"
            {
                return Err(format!(
                    "server `{name}` has `command` with unsupported type `{t}` (expected `stdio`)"
                ));
            }
            let args = match obj.get("args") {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(s) = item.as_str() else {
                            return Err(format!(
                                "server `{name}` field `args` must contain only strings"
                            ));
                        };
                        out.push(s.to_string());
                    }
                    out
                }
                Some(_) => {
                    return Err(format!("server `{name}` field `args` must be an array"));
                }
            };
            let env = parse_string_map(name, "env", obj.get("env"))?;
            let cwd = match obj.get("cwd") {
                None => None,
                Some(v) => Some(
                    v.as_str()
                        .ok_or_else(|| format!("server `{name}` field `cwd` must be a string"))?
                        .to_string(),
                ),
            };
            Ok(McpServer::Stdio {
                command: command.to_string(),
                args,
                env,
                cwd,
            })
        }
        (None, Some(url)) => {
            if url.trim().is_empty() {
                return Err(format!("server `{name}` field `url` must not be empty"));
            }
            if let Some(t) = kind
                && !matches!(t, "http" | "streamable-http")
            {
                return Err(format!(
                    "server `{name}` has `url` with unsupported type `{t}` (expected `http` or `streamable-http`)"
                ));
            }
            let headers = parse_string_map(name, "headers", obj.get("headers"))?;
            Ok(McpServer::Http {
                url: url.to_string(),
                headers,
            })
        }
    }
}

/// Resolve the host's default `pi` agent config directory:
/// `$PI_CODING_AGENT_DIR` if non-empty, otherwise `$HOME/.pi/agent`.
pub fn default_pi_agent_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".pi").join("agent"))
}

/// Create `<run_dir>/pi-agent` for a `pi` run with `--mcp-config`.
///
/// Symlinks `auth.json` and `models.json` from `source_dir` when present
/// (deliberately omitting `settings.json`), and writes `mcp.json` with mode
/// `0600`. The directory lives inside `run_dir`, so workspace cleanup removes
/// it at the end of the run.
pub fn prepare_pi_agent_dir(
    run_dir: &Path,
    source_dir: Option<&Path>,
    config: &McpConfig,
    hard_timeout_secs: u64,
) -> Result<PathBuf, String> {
    let agent_dir = run_dir.join("pi-agent");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&agent_dir)
        .map_err(|e| format!("cannot create {}: {e}", agent_dir.display()))?;
    if let Some(src) = source_dir {
        for file in ["auth.json", "models.json"] {
            let from = src.join(file);
            if from.exists() {
                let to = agent_dir.join(file);
                symlink(&from, &to).map_err(|e| {
                    format!("cannot symlink {} to {}: {e}", from.display(), to.display())
                })?;
            }
        }
    }
    let mcp_path = agent_dir.join("mcp.json");
    let mut json = serde_json::to_vec_pretty(&config.to_pi_mcp_json(hard_timeout_secs))
        .map_err(|e| format!("cannot serialize mcp.json: {e}"))?;
    json.push(b'\n');
    std::fs::write(&mcp_path, json)
        .map_err(|e| format!("cannot write {}: {e}", mcp_path.display()))?;
    let _ = std::fs::set_permissions(&mcp_path, std::fs::Permissions::from_mode(0o600));
    Ok(agent_dir)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("unit-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_stdio_and_http_servers() {
        let cfg = McpConfig::parse(
            r#"{
                "mcpServers": {
                    "fs": {
                        "command": "npx",
                        "args": ["-y", "server-fs"],
                        "env": {"B": "2", "A": "1"},
                        "cwd": "/tmp"
                    },
                    "docs": {
                        "url": "https://example.com/mcp",
                        "headers": {"Authorization": "Bearer x"}
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.servers.len(), 2);

        let acp = cfg.to_acp_json();
        assert_eq!(
            acp,
            json!([
                {
                    "type": "http",
                    "name": "docs",
                    "url": "https://example.com/mcp",
                    "headers": [{"name": "Authorization", "value": "Bearer x"}]
                },
                {
                    "name": "fs",
                    "command": "npx",
                    "args": ["-y", "server-fs"],
                    "env": [{"name": "A", "value": "1"}, {"name": "B", "value": "2"}]
                }
            ])
        );

        let pi = cfg.to_pi_mcp_json(30);
        assert_eq!(
            pi,
            json!({
                "mcpServers": {
                    "docs": {
                        "url": "https://example.com/mcp",
                        "headers": {"Authorization": "Bearer x"},
                        "exposure": "direct",
                        "timeout": 60
                    },
                    "fs": {
                        "command": "npx",
                        "args": ["-y", "server-fs"],
                        "env": {"A": "1", "B": "2"},
                        "cwd": "/tmp",
                        "exposure": "direct",
                        "timeout": 60
                    }
                }
            })
        );

        let pi_long = cfg.to_pi_mcp_json(180);
        assert_eq!(pi_long["mcpServers"]["fs"]["timeout"], 180);

        let codex = cfg.to_codex_config_json(30);
        assert_eq!(
            codex,
            json!({
                "docs": {
                    "url": "https://example.com/mcp",
                    "http_headers": {"Authorization": "Bearer x"},
                    "tool_timeout_sec": 60
                },
                "fs": {
                    "command": "npx",
                    "args": ["-y", "server-fs"],
                    "env": {"A": "1", "B": "2"},
                    "cwd": "/tmp",
                    "tool_timeout_sec": 60
                }
            })
        );
        let codex_long = cfg.to_codex_config_json(180);
        assert_eq!(codex_long["fs"]["tool_timeout_sec"], 180);
    }

    #[test]
    fn rejects_invalid_configs() {
        for bad in [
            "not json",
            "[]",
            "{}",
            r#"{"mcpServers": []}"#,
            r#"{"mcpServers": {"": {"command": "x"}}}"#,
            r#"{"mcpServers": {"a": {}}}"#,
            r#"{"mcpServers": {"a": {"command": "x", "url": "https://e"}}}"#,
            r#"{"mcpServers": {"a": {"command": " "}}}"#,
            r#"{"mcpServers": {"a": {"url": ""}}}"#,
            r#"{"mcpServers": {"a": {"command": "x", "type": "http"}}}"#,
            r#"{"mcpServers": {"a": {"url": "https://e", "type": "sse"}}}"#,
            r#"{"mcpServers": {"a": {"command": "x", "args": [1]}}}"#,
            r#"{"mcpServers": {"a": {"command": "x", "env": {"K": 1}}}}"#,
        ] {
            assert!(McpConfig::parse(bad).is_err(), "expected error for: {bad}");
        }
    }

    #[test]
    fn prepares_pi_agent_dir_without_settings_json() {
        let dir = scratch("pi-agent");
        let src = dir.join("host-agent");
        let run_dir = dir.join("run");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(src.join("auth.json"), r#"{"ok":true}"#).unwrap();
        std::fs::write(src.join("models.json"), r#"{"m":[]}"#).unwrap();
        std::fs::write(src.join("settings.json"), r#"{"ignored":true}"#).unwrap();

        let cfg = McpConfig::parse(r#"{"mcpServers":{"s":{"command":"echo"}}}"#).unwrap();
        let agent_dir = prepare_pi_agent_dir(&run_dir, Some(&src), &cfg, 90).unwrap();
        assert_eq!(agent_dir, run_dir.join("pi-agent"));
        assert!(agent_dir.join("auth.json").is_symlink());
        assert!(agent_dir.join("models.json").is_symlink());
        assert!(!agent_dir.join("settings.json").exists());
        let mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(agent_dir.join("mcp.json")).unwrap())
                .unwrap();
        assert_eq!(mcp["mcpServers"]["s"]["exposure"], "direct");
        assert_eq!(mcp["mcpServers"]["s"]["timeout"], 90);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
