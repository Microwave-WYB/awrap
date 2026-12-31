//! The fixture harness: replays a POSIX shell script.
//!
//! The script gets the same environment as a real agent (`AWRAP_SOCKET`,
//! `AWRAP_TOKEN`, `AWRAP_MCP_CONFIG`, ...) so it can exercise both the MCP
//! path and the `awrap submit` path deterministically.

use std::io::{self, Write};
use std::path::Path;

use super::{LaunchContext, LaunchPlan, base_env, base_env_remove};

pub fn plan(script: &Path, ctx: &LaunchContext<'_>) -> LaunchPlan {
    LaunchPlan {
        program: "sh".into(),
        args: vec![script.into()],
        env: base_env(ctx),
        env_remove: base_env_remove(),
        stdin: None,
        cwd: ctx.cwd.to_path_buf(),
    }
}

/// Append the launch argv to `log` (the `AWRAP_FIXTURE_LOG` file).
pub fn record_invocation(log: &Path, plan: &LaunchPlan) -> io::Result<()> {
    let mut line = String::from("launch:");
    for part in std::iter::once(&plan.program).chain(plan.args.iter()) {
        line.push(' ');
        line.push_str(&part.to_string_lossy());
    }
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?
        .write_all(line.as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn runs_script_with_sh_and_protocol_env() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let plan = plan(Path::new("replay.sh"), &fixture.ctx(true));
        assert_eq!(plan.program, "sh");
        assert_eq!(args(&plan), vec!["replay.sh"]);
        assert_eq!(plan.env_value("AWRAP_MODE").unwrap(), "patch");
        assert_eq!(
            plan.env_value("AWRAP_MCP_CONFIG").unwrap(),
            "/run/x/mcp.json"
        );
        assert!(plan.stdin.is_none());
    }
}
