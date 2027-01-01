//! The fixture harness: a POSIX shell script that speaks the pi RPC protocol
//! (reads `get_state`, `prompt` and `steer` lines on stdin, writes
//! `response` and `agent_settled` lines on stdout). Used for deterministic
//! tests of the whole run loop.

use std::path::Path;

use super::{LaunchContext, LaunchPlan, base_env, base_env_remove};

pub fn plan(script: &Path, ctx: &LaunchContext<'_>) -> LaunchPlan {
    let mut env = base_env(ctx);
    if let Some(mcp_path) = ctx.mcp_config_path {
        env.push(("AWRAP_MCP_CONFIG".into(), mcp_path.into()));
    }
    LaunchPlan {
        program: "sh".into(),
        args: vec![script.into()],
        env,
        env_remove: base_env_remove(),
        cwd: ctx.cwd.to_path_buf(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::Fixture;
    use super::*;

    #[test]
    fn runs_script_with_sh_and_protocol_env() {
        let fixture = Fixture::new(HostEnv::default());
        let plan = plan(Path::new("/s/replay.sh"), &fixture.ctx(false));
        assert_eq!(plan.program, "sh");
        assert_eq!(plan.args_lossy(), ["/s/replay.sh"]);
        assert_eq!(plan.cwd, Path::new("/work/project"));
        assert!(plan.env_value("AWRAP_OUT").is_some());
        assert_eq!(
            plan.env_value("AWRAP_MODE"),
            Some(std::ffi::OsStr::new("content"))
        );
        assert!(plan.env_value("AWRAP_MCP_CONFIG").is_none());
        assert!(plan.env_remove.iter().any(|k| k == "GIT_INDEX_FILE"));

        let mut ctx = fixture.ctx(false);
        ctx.mcp_config_path = Some(Path::new("/w/mcp.json"));
        let plan = super::plan(Path::new("/s/replay.sh"), &ctx);
        assert_eq!(
            plan.env_value("AWRAP_MCP_CONFIG"),
            Some(std::ffi::OsStr::new("/w/mcp.json"))
        );
    }
}
