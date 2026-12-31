//! The generic command harness: any program that reads the prompt on stdin
//! and submits with `awrap submit`.

use super::{LaunchContext, LaunchPlan, base_env, base_env_remove};

pub fn plan(program: &str, args: &[String], ctx: &LaunchContext<'_>) -> LaunchPlan {
    LaunchPlan {
        program: program.into(),
        args: args.iter().map(Into::into).collect(),
        env: base_env(ctx),
        env_remove: base_env_remove(),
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

    #[test]
    fn passes_argv_and_prompt_on_stdin() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let plan = plan(
            "my-agent",
            &["--fast".to_string(), "-v".to_string()],
            &fixture.ctx(false),
        );
        assert_eq!(plan.program, "my-agent");
        assert_eq!(args(&plan), vec!["--fast", "-v"]);
        assert_eq!(plan.stdin.as_deref(), Some("Write a poem.".as_bytes()));
        assert_eq!(
            plan.env_value("AWRAP_PROMPT_FILE").unwrap(),
            "/run/x/prompt.md"
        );
        assert_eq!(
            plan.env_value("AWRAP_TOKEN").unwrap(),
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(plan.cwd, std::path::PathBuf::from("/work/project"));
    }
}
