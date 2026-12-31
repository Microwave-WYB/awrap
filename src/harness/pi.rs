//! The `pi` coding agent harness.
//!
//! pi runs with a throwaway `--agent-dir` inside the run directory: the
//! user's `auth.json` and `models.json` are symlinked in, `settings.json` is
//! copied without its resource keys (packages, extensions, skills, prompts,
//! themes), and an `mcp.json` holding only the awrap server is written. pi
//! starts with `--no-extensions`. The user's own agent directory is never
//! modified.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::{
    LaunchContext, LaunchPlan, base_env, base_env_remove, mcp_server_entry, protocol_instructions,
};

/// pi's default MCP tool-call timeout; slower gates would lose their result.
pub const PI_DEFAULT_MCP_TIMEOUT_SECS: u64 = 60;

/// `settings.json` keys that make pi install or load resources relative to
/// the agent directory.
pub const RESOURCE_SETTINGS: [&str; 5] = ["packages", "extensions", "skills", "prompts", "themes"];

/// The user's pi agent directory: `$PI_CODING_AGENT_DIR` or `~/.pi/agent`.
pub fn host_agent_dir(ctx: &LaunchContext<'_>) -> Option<PathBuf> {
    ctx.host
        .pi_agent_dir
        .clone()
        .or_else(|| ctx.host.home.as_ref().map(|h| h.join(".pi").join("agent")))
}

/// Create the per-run agent directory and return its path.
pub fn prepare_agent_dir(ctx: &LaunchContext<'_>) -> io::Result<PathBuf> {
    let dir = ctx.run_dir.join("pi-agent");
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    if let Some(host) = host_agent_dir(ctx) {
        for name in ["auth.json", "models.json"] {
            let source = host.join(name);
            if source.is_file() {
                std::os::unix::fs::symlink(&source, dir.join(name))?;
            }
        }
        let settings = host.join("settings.json");
        if settings.is_file() {
            if let Some(cleaned) = clean_settings(&fs::read_to_string(&settings)?) {
                fs::write(dir.join("settings.json"), cleaned)?;
            }
        }
    }
    let mut server = mcp_server_entry(ctx.exe, ctx.socket, ctx.token, ctx.mode);
    if let Some(entry) = server.as_object_mut() {
        entry.insert("exposure".into(), json!("direct"));
        let timeout = ctx.hard_timeout.as_secs().max(PI_DEFAULT_MCP_TIMEOUT_SECS);
        entry.insert("timeout".into(), json!(timeout));
    }
    let config = json!({ "mcpServers": { "awrap": server } });
    let text = serde_json::to_string_pretty(&config).map_err(io::Error::other)?;
    fs::write(dir.join("mcp.json"), text)?;
    Ok(dir)
}

/// Host settings without resource keys, or `None` when they are not a JSON
/// object (pi then runs on defaults).
pub fn clean_settings(text: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object_mut()?;
    for key in RESOURCE_SETTINGS {
        object.remove(key);
    }
    serde_json::to_string_pretty(&value).ok()
}

pub fn plan(ctx: &LaunchContext<'_>, agent_dir: &Path) -> LaunchPlan {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-p".into(),
        "--mode".into(),
        "json".into(),
        "--no-session".into(),
        "--no-approve".into(),
        "--no-extensions".into(),
    ];
    if let Some(model) = ctx.model {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(effort) = ctx.effort {
        args.push("--thinking".into());
        args.push(effort.as_str().into());
    }
    args.push("--agent-dir".into());
    args.push(agent_dir.into());
    args.push("--append-system-prompt".into());
    args.push(protocol_instructions(ctx.mode, true).into());
    LaunchPlan {
        program: "pi".into(),
        args,
        env: base_env(ctx),
        env_remove: {
            let mut remove = base_env_remove();
            remove.push("PI_CODING_AGENT_DIR".into());
            remove
        },
        stdin: Some(ctx.prompt.as_bytes().to_vec()),
        cwd: ctx.cwd.to_path_buf(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::*;
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("unit-pi-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builds_print_mode_argv() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let plan = plan(&fixture.ctx(false), Path::new("/run/x/pi-agent"));
        let argv = args(&plan);
        assert_eq!(plan.program, "pi");
        assert_eq!(
            &argv[..12],
            [
                "-p",
                "--mode",
                "json",
                "--no-session",
                "--no-approve",
                "--no-extensions",
                "--model",
                "provider/model",
                "--thinking",
                "high",
                "--agent-dir",
                "/run/x/pi-agent"
            ]
        );
        assert_eq!(argv[12], "--append-system-prompt");
        assert!(argv[13].contains("`submit` tool of the `awrap` MCP server"));
        assert_eq!(plan.stdin.as_deref(), Some("Write a poem.".as_bytes()));
        assert!(plan.env_remove.iter().any(|k| k == "PI_CODING_AGENT_DIR"));
        assert!(plan.env_remove.iter().any(|k| k == "GIT_DIR"));
    }

    #[test]
    fn omits_optional_flags() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let mut ctx = fixture.ctx(false);
        ctx.model = None;
        ctx.effort = None;
        let argv = args(&plan(&ctx, Path::new("/a")));
        assert!(!argv.iter().any(|a| a == "--model" || a == "--thinking"));
    }

    #[test]
    fn agent_dir_links_auth_copies_settings_and_leaves_host_alone() {
        let root = scratch("agent-dir");
        let host_dir = root.join("host-agent");
        fs::create_dir_all(&host_dir).unwrap();
        fs::write(host_dir.join("auth.json"), "{\"secret\":1}").unwrap();
        fs::write(
            host_dir.join("settings.json"),
            r#"{"theme":"dark","packages":["npm:x"],"extensions":["../e"],"skills":[],"prompts":[],"themes":[]}"#,
        )
        .unwrap();
        fs::write(host_dir.join("mcp.json"), "{\"mcpServers\":{\"mine\":{}}}").unwrap();
        let run_dir = root.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let host = HostEnv {
            pi_agent_dir: Some(host_dir.clone()),
            home: Some(root.join("home-unused")),
            path: None,
        };
        let fixture = Fixture::new(run_dir.clone(), host);
        let ctx = fixture.ctx(false);

        let agent_dir = prepare_agent_dir(&ctx).unwrap();
        assert_eq!(agent_dir, run_dir.join("pi-agent"));
        let auth = agent_dir.join("auth.json");
        assert!(
            fs::symlink_metadata(&auth)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&auth).unwrap(), host_dir.join("auth.json"));
        let settings = agent_dir.join("settings.json");
        assert!(
            !fs::symlink_metadata(&settings)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let copied: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(copied, serde_json::json!({ "theme": "dark" }));
        assert!(!agent_dir.join("models.json").exists());

        let mcp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("mcp.json")).unwrap()).unwrap();
        let servers = mcp["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["awrap"]["exposure"], "direct");
        assert_eq!(servers["awrap"]["timeout"], 300);
        assert_eq!(
            servers["awrap"]["env"]["AWRAP_TOKEN"],
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(servers["awrap"]["args"][1], "mcp-server");

        // Removing the run directory removes the links, not their targets.
        fs::remove_dir_all(&run_dir).unwrap();
        assert_eq!(
            fs::read_to_string(host_dir.join("auth.json")).unwrap(),
            "{\"secret\":1}"
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("mcp.json")).unwrap(),
            "{\"mcpServers\":{\"mine\":{}}}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mcp_timeout_never_below_pi_default() {
        let root = scratch("timeout");
        let fixture = Fixture::new(root.clone(), HostEnv::default());
        let mut ctx = fixture.ctx(false);
        ctx.hard_timeout = std::time::Duration::from_secs(5);
        let dir = prepare_agent_dir(&ctx).unwrap();
        let mcp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["awrap"]["timeout"], 60);
        assert!(!dir.join("settings.json").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn non_object_settings_are_dropped() {
        assert_eq!(clean_settings("[1]"), None);
        assert_eq!(clean_settings("not json"), None);
    }

    #[test]
    fn host_dir_falls_back_to_home() {
        let host = HostEnv {
            home: Some("/home/user".into()),
            ..HostEnv::default()
        };
        let fixture = Fixture::new("/run/x".into(), host);
        assert_eq!(
            host_agent_dir(&fixture.ctx(false)),
            Some(PathBuf::from("/home/user/.pi/agent"))
        );
    }
}
