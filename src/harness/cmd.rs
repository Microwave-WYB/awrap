//! The cmd harness: any command. It gets the prompt on stdin and `$AWRAP_OUT`
//! in content mode; its exit ends the one and only turn.

use super::{LaunchContext, LaunchPlan, base_env, base_env_remove};

pub fn plan(program: &str, args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    LaunchPlan {
        program: program.into(),
        args: args.iter().map(Into::into).collect(),
        env: base_env(ctx),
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
    fn passes_argv_through() {
        let fixture = Fixture::new(HostEnv::default());
        let plan = plan(
            "my-agent",
            &["--fast".into(), "-v".into()],
            &fixture.ctx(true),
        );
        assert_eq!(plan.program, "my-agent");
        assert_eq!(plan.args_lossy(), ["--fast", "-v"]);
        assert!(plan.env_value("AWRAP_OUT").is_none());
    }
}
