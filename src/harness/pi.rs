//! The `pi` coding agent harness.
//!
//! pi runs with a throwaway `--agent-dir` inside the run directory: the
//! user's `auth.json` and `models.json` are symlinked in, `settings.json` is
//! copied, and an `mcp.json` holding only the awrap server is written. The
//! user's own agent directory is never modified.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::{LaunchContext, LaunchPlan, base_env, mcp_server_entry, protocol_instructions};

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
            fs::copy(&settings, dir.join("settings.json"))?;
        }
    }
    let mut server = mcp_server_entry(ctx.exe, ctx.socket, ctx.token);
    if let Some(entry) = server.as_object_mut() {
        entry.insert("exposure".into(), json!("direct"));
    }
    let config = json!({ "mcpServers": { "awrap": server } });
    let text = serde_json::to_string_pretty(&config).map_err(io::Error::other)?;
    fs::write(dir.join("mcp.json"), text)?;
    Ok(dir)
}

pub fn plan(ctx: &LaunchContext<'_>, agent_dir: &Path) -> LaunchPlan {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-p".into(),
        "--mode".into(),
        "json".into(),
        "--no-session".into(),
        "--no-approve".into(),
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
        env_remove: vec!["PI_CODING_AGENT_DIR".into()],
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
            &argv[..11],
            [
                "-p",
                "--mode",
                "json",
                "--no-session",
                "--no-approve",
                "--model",
                "provider/model",
                "--thinking",
                "high",
                "--agent-dir",
                "/run/x/pi-agent"
            ]
        );
        assert_eq!(argv[11], "--append-system-prompt");
        assert!(argv[12].contains("`submit` tool of the `awrap` MCP server"));
        assert_eq!(plan.stdin.as_deref(), Some("Write a poem.".as_bytes()));
        assert_eq!(
            plan.env_remove,
            vec![std::ffi::OsString::from("PI_CODING_AGENT_DIR")]
        );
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
        fs::write(host_dir.join("settings.json"), "{\"theme\":\"dark\"}").unwrap();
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
        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            "{\"theme\":\"dark\"}"
        );
        assert!(!agent_dir.join("models.json").exists());

        let mcp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("mcp.json")).unwrap()).unwrap();
        let servers = mcp["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["awrap"]["exposure"], "direct");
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
