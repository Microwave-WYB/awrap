//! The `agy` (Antigravity CLI) harness.
//!
//! agy has no per-run MCP config flag, so awrap leaves the user's MCP config
//! alone and the agent submits with the `awrap submit` command instead. The
//! protocol instructions are prepended to the prompt.

use super::{
    HarnessError, LaunchContext, LaunchPlan, base_env, base_env_remove, protocol_instructions,
};
use crate::config::Effort;

/// Linux limits a single argv string to 128 KiB; agy takes the prompt as one.
pub const MAX_PROMPT_BYTES: usize = 120 * 1024;

/// agy accepts none|low|medium|high|xhigh|max.
pub fn effort_arg(effort: Effort) -> &'static str {
    match effort {
        Effort::Off => "none",
        Effort::Minimal | Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

pub fn combined_prompt(ctx: &LaunchContext<'_>) -> String {
    format!(
        "{}\n\n---\n\n{}",
        protocol_instructions(ctx.mode, false),
        ctx.prompt
    )
}

pub fn plan(ctx: &LaunchContext<'_>) -> Result<LaunchPlan, HarnessError> {
    let prompt = combined_prompt(ctx);
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(HarnessError::Invalid(format!(
            "agy takes the prompt as one argument; {} bytes exceeds the {MAX_PROMPT_BYTES}-byte limit",
            prompt.len()
        )));
    }
    let mut args: Vec<String> = vec![
        "--dangerously-skip-permissions".into(),
        "--print".into(),
        prompt,
        "--output-format".into(),
        "stream-json".into(),
        "--no-server".into(),
    ];
    if let Some(model) = ctx.model {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(effort) = ctx.effort {
        args.push("--effort".into());
        args.push(effort_arg(effort).into());
    }
    Ok(LaunchPlan {
        program: "agy".into(),
        args: args.into_iter().map(Into::into).collect(),
        env: base_env(ctx),
        env_remove: base_env_remove(),
        stdin: None,
        cwd: ctx.cwd.to_path_buf(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::HostEnv;
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn builds_headless_argv() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let plan = plan(&fixture.ctx(false)).unwrap();
        let argv = args(&plan);
        assert_eq!(plan.program, "agy");
        assert_eq!(argv[0], "--dangerously-skip-permissions");
        assert_eq!(argv[1], "--print");
        assert!(argv[2].starts_with("You are running under awrap."));
        assert!(argv[2].contains("awrap submit --file"));
        assert!(argv[2].ends_with("Write a poem."));
        assert_eq!(
            &argv[3..],
            [
                "--output-format",
                "stream-json",
                "--no-server",
                "--model",
                "provider/model",
                "--effort",
                "high"
            ]
        );
        assert!(plan.stdin.is_none());
        assert!(plan.env_value("AWRAP_SOCKET").is_some());
    }

    #[test]
    fn maps_effort_levels() {
        assert_eq!(effort_arg(Effort::Off), "none");
        assert_eq!(effort_arg(Effort::Minimal), "low");
        assert_eq!(effort_arg(Effort::Max), "max");
    }

    #[test]
    fn rejects_oversized_prompt() {
        let fixture = Fixture::new("/run/x".into(), HostEnv::default());
        let big = "x".repeat(MAX_PROMPT_BYTES + 1);
        let mut ctx = fixture.ctx(false);
        ctx.prompt = &big;
        assert!(plan(&ctx).is_err());
    }
}
