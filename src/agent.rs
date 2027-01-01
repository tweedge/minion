use std::time::Duration;

use crate::config::{AgentMode, Config};
use crate::github::PullRequest;
use crate::host_agent;
use crate::prompt::build_prompt;
use crate::sandbox::{CommandOutput, Sandbox, SandboxSession, prompt_argv};
use crate::workspace::Workspace;

/// How much of the failing command's stderr/stdout tail goes into feedback.
const OUTPUT_TAIL_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    Succeeded { new_head: String },
    Failed { last_error: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResult {
    pub outcome: AgentOutcome,
    pub attempts_used: u32,
    pub attempts_this_run: u32,
}

enum AttemptOutcome {
    Succeeded(String),
    /// Pushing was rejected; retrying would not help.
    PushFailed(String),
    Retry(String),
}

/// Extra instructions for the agent: inline `agent.instructions` when
/// non-blank, otherwise the contents of `instructions_file`, otherwise none.
/// A file that cannot be read is reported on stderr and treated as absent.
pub fn load_instructions(cfg: &Config) -> Option<String> {
    if let Some(inline) = cfg
        .agent
        .instructions
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        return Some(inline.to_string());
    }

    let path = cfg.resolved_instructions_file()?;
    match std::fs::read_to_string(&path) {
        Ok(contents) if !contents.trim().is_empty() => Some(contents),
        Ok(_) => None,
        Err(err) => {
            eprintln!(
                "minion-maintainer: failed to read instructions file {}: {err}",
                path.display()
            );
            None
        }
    }
}

/// Runs the agent for attempts `prior_attempts + 1 ..= max_attempts`, feeding
/// the previous failure back into the next prompt. A successful push ends the
/// loop with `Succeeded`; a rejected push ends it with `Failed` immediately.
pub async fn run_attempts(
    workspace: &Workspace,
    pr: &PullRequest,
    cfg: &Config,
    sandbox: &Sandbox,
    token: &str,
    api_key: Option<&str>,
    prior_attempts: u32,
) -> AgentResult {
    let max_attempts = cfg.agent.max_attempts;
    if prior_attempts >= max_attempts {
        return AgentResult {
            outcome: AgentOutcome::Failed {
                last_error: "no attempts remaining".to_string(),
            },
            attempts_used: prior_attempts,
            attempts_this_run: 0,
        };
    }

    let instructions = load_instructions(cfg);
    let timeout = Duration::from_secs(cfg.agent.timeout_secs);
    let mut previous_feedback: Option<String> = None;
    let mut attempt = prior_attempts;

    while attempt < max_attempts {
        attempt += 1;
        let result = run_one_attempt(
            workspace,
            pr,
            cfg,
            sandbox,
            token,
            api_key,
            instructions.as_deref(),
            attempt,
            previous_feedback.as_deref(),
            timeout,
        )
        .await;
        let attempts_this_run = attempt - prior_attempts;
        match result {
            AttemptOutcome::Succeeded(new_head) => {
                return AgentResult {
                    outcome: AgentOutcome::Succeeded { new_head },
                    attempts_used: attempt,
                    attempts_this_run,
                };
            }
            AttemptOutcome::PushFailed(error) => {
                return AgentResult {
                    outcome: AgentOutcome::Failed { last_error: error },
                    attempts_used: attempt,
                    attempts_this_run,
                };
            }
            AttemptOutcome::Retry(detail) => {
                previous_feedback = Some(format!("Attempt {attempt} failed: {detail}"));
            }
        }
    }

    let last_error = previous_feedback.unwrap_or_else(|| "no attempts ran".to_string());
    AgentResult {
        outcome: AgentOutcome::Failed { last_error },
        attempts_used: max_attempts,
        attempts_this_run: max_attempts - prior_attempts,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_one_attempt(
    workspace: &Workspace,
    pr: &PullRequest,
    cfg: &Config,
    sandbox: &Sandbox,
    token: &str,
    api_key: Option<&str>,
    instructions: Option<&str>,
    attempt: u32,
    previous_feedback: Option<&str>,
    timeout: Duration,
) -> AttemptOutcome {
    let prompt = build_prompt(pr, instructions, attempt, previous_feedback);

    match cfg.agent.mode {
        AgentMode::Host => {
            let Some(api_key) = api_key else {
                return AttemptOutcome::Retry("host agent API key not configured".to_string());
            };
            // A host-mode attempt shares one sandbox session: the model's
            // commands and the verification command run in the same session,
            // and the session is always finished before returning.
            let mut session = match sandbox.session(workspace.path()).await {
                Ok(session) => session,
                Err(err) => {
                    return AttemptOutcome::Retry(format!(
                        "host agent failed to start sandbox session: {err:#}"
                    ));
                }
            };
            let outcome =
                run_host_attempt(workspace, cfg, &mut session, api_key, &prompt, timeout).await;
            // Finish the session on every path (errors, timeouts, success)
            // before touching the remote, then push as usual.
            session.finish().await;
            return match outcome {
                AttemptOutcome::Succeeded(new_head) => match workspace.push(token).await {
                    Ok(()) => AttemptOutcome::Succeeded(new_head),
                    Err(err) => AttemptOutcome::PushFailed(format!("failed to push: {err:#}")),
                },
                other => other,
            };
        }
        AgentMode::External => {
            let (argv, stdin) = prompt_argv(&cfg.agent.command, &prompt);

            match sandbox
                .run(workspace.path(), &argv, stdin.as_deref(), timeout)
                .await
            {
                Err(err) => return AttemptOutcome::Retry(format!("agent failed to run: {err:#}")),
                Ok(out) if out.timed_out => {
                    return AttemptOutcome::Retry(with_output_tail("agent timed out", &out));
                }
                Ok(out) if !out.success => {
                    return AttemptOutcome::Retry(with_output_tail(
                        &format!("agent exited with code {:?}", out.exit_code),
                        &out,
                    ));
                }
                Ok(_) => {}
            }
        }
    }

    let new_head = match workspace.new_head().await {
        Ok(Some(sha)) => sha,
        Ok(None) => return AttemptOutcome::Retry("agent made no new commit".to_string()),
        Err(err) => return AttemptOutcome::Retry(format!("{err:#}")),
    };

    if !cfg.agent.verify_command.is_empty() {
        match sandbox
            .run(workspace.path(), &cfg.agent.verify_command, None, timeout)
            .await
        {
            Err(err) => {
                return AttemptOutcome::Retry(format!("verification failed to run: {err:#}"));
            }
            Ok(out) if out.timed_out => {
                return AttemptOutcome::Retry(with_output_tail(
                    "verification command timed out",
                    &out,
                ));
            }
            Ok(out) if !out.success => {
                return AttemptOutcome::Retry(with_output_tail(
                    &format!("verification command exited with code {:?}", out.exit_code),
                    &out,
                ));
            }
            Ok(_) => {}
        }
    }

    match workspace.push(token).await {
        Ok(()) => AttemptOutcome::Succeeded(new_head),
        Err(err) => AttemptOutcome::PushFailed(format!("failed to push: {err:#}")),
    }
}

/// Runs one host-mode attempt inside its sandbox session: the model loop,
/// then the new-commit and verification checks (verification runs through
/// the same session, so it sees tools installed during the attempt). On
/// success the returned `Succeeded(new_head)` means "verified and ready to
/// push"; the caller finishes the session and pushes. The session is never
/// finished here.
async fn run_host_attempt(
    workspace: &Workspace,
    cfg: &Config,
    session: &mut SandboxSession,
    api_key: &str,
    prompt: &str,
    timeout: Duration,
) -> AttemptOutcome {
    if let Err(err) =
        host_agent::run_attempt(workspace.path(), cfg, session, api_key, prompt, timeout).await
    {
        return AttemptOutcome::Retry(format!("host agent failed: {err:#}"));
    }

    let new_head = match workspace.new_head().await {
        Ok(Some(sha)) => sha,
        Ok(None) => return AttemptOutcome::Retry("agent made no new commit".to_string()),
        Err(err) => return AttemptOutcome::Retry(format!("{err:#}")),
    };

    if !cfg.agent.verify_command.is_empty() {
        match session.run(&cfg.agent.verify_command, None, timeout).await {
            Err(err) => {
                return AttemptOutcome::Retry(format!("verification failed to run: {err:#}"));
            }
            Ok(out) if out.timed_out => {
                return AttemptOutcome::Retry(with_output_tail(
                    "verification command timed out",
                    &out,
                ));
            }
            Ok(out) if !out.success => {
                return AttemptOutcome::Retry(with_output_tail(
                    &format!("verification command exited with code {:?}", out.exit_code),
                    &out,
                ));
            }
            Ok(_) => {}
        }
    }

    AttemptOutcome::Succeeded(new_head)
}

fn with_output_tail(headline: &str, out: &CommandOutput) -> String {
    match output_tail(&out.stdout, &out.stderr) {
        Some(tail) => format!("{headline}\n{tail}"),
        None => headline.to_string(),
    }
}

/// The last `OUTPUT_TAIL_CHARS` characters of stderr followed by stdout,
/// trimmed, or `None` when both are blank.
fn output_tail(stdout: &str, stderr: &str) -> Option<String> {
    let mut combined = String::new();
    if !stderr.trim().is_empty() {
        combined.push_str(stderr.trim_end());
    }
    if !stdout.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stdout.trim_end());
    }
    let start = combined.trim_start();
    if start.is_empty() {
        return None;
    }
    let tail = tail_chars(start, OUTPUT_TAIL_CHARS);
    let tail = tail.trim();
    if tail.is_empty() {
        None
    } else {
        Some(tail.to_string())
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    text.chars().skip(count - max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, SandboxBackend, SandboxConfig};
    use crate::github::CheckContext;
    use crate::workspace::{CloneOptions, cleanup, clone_pr};
    use std::path::{Path, PathBuf};
    use std::process::Output;
    use tempfile::TempDir;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn git(cwd: &Path, args: &[&str]) -> Output {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git should run")
    }

    fn git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = git(cwd, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit_file(repo: &Path, name: &str, contents: &str, message: &str) {
        std::fs::write(repo.join(name), contents).unwrap();
        git_ok(repo, &["add", "-A"]);
        git_ok(
            repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
    }

    struct Fixture {
        _tmp: TempDir,
        tmp_path: PathBuf,
        bare: PathBuf,
        branch: String,
        head_oid: String,
        work_root: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let tmp = tempfile::tempdir().unwrap();
            let tmp_path = tmp.path().to_path_buf();
            let bare = tmp_path.join("owner").join("repo.git");
            std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
            git_ok(
                &tmp_path,
                &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
            );
            let seed = tmp_path.join("seed");
            git_ok(&tmp_path, &["init", "-b", "main", seed.to_str().unwrap()]);
            commit_file(&seed, "file.txt", "base\n", "initial");
            let branch = "dependabot/x".to_string();
            git_ok(&seed, &["checkout", "-q", "-b", &branch]);
            commit_file(&seed, "file.txt", "base\npr\n", "pr change");
            git_ok(
                &seed,
                &[
                    "push",
                    "-q",
                    bare.to_str().unwrap(),
                    &format!("HEAD:refs/heads/{branch}"),
                ],
            );
            let head_oid = git_ok(&seed, &["rev-parse", "HEAD"]);
            let work_root = tmp_path.join("work");
            Fixture {
                _tmp: tmp,
                tmp_path,
                bare,
                branch,
                head_oid,
                work_root,
            }
        }

        fn base_url(&self) -> String {
            format!("file://{}", self.tmp_path.display())
        }

        async fn clone(&self) -> Workspace {
            let base_url = self.base_url();
            clone_pr(&CloneOptions {
                work_root: &self.work_root,
                key: "owner/repo#7",
                git_base_url: &base_url,
                repo: "owner/repo",
                head_ref: &self.branch,
                head_oid: &self.head_oid,
                token: "",
            })
            .await
            .unwrap()
        }

        fn bare_ref(&self, name: &str) -> String {
            git_ok(
                &self.tmp_path,
                &[
                    "--git-dir",
                    self.bare.to_str().unwrap(),
                    "rev-parse",
                    &format!("refs/heads/{name}"),
                ],
            )
        }

        fn pr(&self) -> PullRequest {
            PullRequest {
                repo: "owner/repo".to_string(),
                number: 7,
                title: "Bump thing".to_string(),
                url: "https://example.invalid/owner/repo/pull/7".to_string(),
                author_login: "dependabot".to_string(),
                author_is_bot: true,
                is_draft: false,
                head_ref: self.branch.clone(),
                head_oid: self.head_oid.clone(),
                base_ref: "main".to_string(),
                is_cross_repository: false,
                mergeable: Some("MERGEABLE".to_string()),
                merge_state_status: Some("UNSTABLE".to_string()),
                changed_files: 1,
                checks: vec![CheckContext::CheckRun {
                    name: "ci".to_string(),
                    status: Some("COMPLETED".to_string()),
                    conclusion: Some("FAILURE".to_string()),
                    details_url: None,
                }],
                rollup_state: Some("FAILURE".to_string()),
            }
        }
    }

    fn custom_sandbox() -> Sandbox {
        Sandbox::new(
            &SandboxConfig {
                backend: SandboxBackend::Custom,
                command: strings(&["sh", "-c", "exec \"$@\"", "wrap"]),
                ..SandboxConfig::default()
            },
            &[],
        )
        .unwrap()
    }

    fn config_with(command: &[&str], max_attempts: u32) -> Config {
        Config {
            agent: AgentConfig {
                enabled: true,
                command: strings(command),
                max_attempts,
                timeout_secs: 30,
                ..AgentConfig::default()
            },
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn succeeds_on_first_attempt_and_pushes() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let cfg = config_with(
            &[
                "sh",
                "-c",
                "echo change >> file.txt && git add file.txt && git commit -qm fix",
            ],
            3,
        );
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        let local_head = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_ne!(local_head, fx.head_oid);
        assert_eq!(
            result,
            AgentResult {
                outcome: AgentOutcome::Succeeded {
                    new_head: local_head.clone()
                },
                attempts_used: 1,
                attempts_this_run: 1,
            }
        );
        assert_eq!(fx.bare_ref(&fx.branch), local_head);
        cleanup(ws);
    }

    #[tokio::test]
    async fn fails_once_then_succeeds_with_second_attempt() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let cfg = config_with(
            &[
                "sh",
                "-c",
                "if [ -f .marker ]; then echo ok >> file.txt && git add file.txt && git commit -qm fix; else touch .marker; exit 1; fi",
            ],
            3,
        );
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        let local_head = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_eq!(
            result,
            AgentResult {
                outcome: AgentOutcome::Succeeded {
                    new_head: local_head.clone()
                },
                attempts_used: 2,
                attempts_this_run: 2,
            }
        );
        assert_eq!(fx.bare_ref(&fx.branch), local_head);
        cleanup(ws);
    }

    #[tokio::test]
    async fn fails_when_agent_never_commits() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let cfg = config_with(&["sh", "-c", "true"], 2);
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        assert_eq!(result.attempts_used, 2);
        assert_eq!(result.attempts_this_run, 2);
        match result.outcome {
            AgentOutcome::Failed { last_error } => {
                assert!(last_error.contains("no new commit"), "{last_error}");
                assert!(last_error.contains("Attempt 2 failed"), "{last_error}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
        assert_eq!(fx.bare_ref(&fx.branch), fx.head_oid);
        assert_eq!(git_ok(ws.path(), &["rev-parse", "HEAD"]), fx.head_oid);
        cleanup(ws);
    }

    #[tokio::test]
    async fn fails_when_verification_command_fails() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let mut cfg = config_with(
            &[
                "sh",
                "-c",
                "echo change >> file.txt && git add file.txt && git commit -qm fix",
            ],
            1,
        );
        cfg.agent.verify_command = strings(&["sh", "-c", "echo broken >&2; exit 7"]);
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        assert_eq!(result.attempts_used, 1);
        assert_eq!(result.attempts_this_run, 1);
        match result.outcome {
            AgentOutcome::Failed { last_error } => {
                assert!(
                    last_error.contains("verification command exited with code Some(7)"),
                    "{last_error}"
                );
                assert!(last_error.contains("broken"), "{last_error}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
        assert_eq!(fx.bare_ref(&fx.branch), fx.head_oid);
        cleanup(ws);
    }

    #[tokio::test]
    async fn verification_passes_after_agent_commit() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let mut cfg = config_with(
            &[
                "sh",
                "-c",
                "echo change >> file.txt && git add file.txt && git commit -qm fix",
            ],
            2,
        );
        cfg.agent.verify_command = strings(&["sh", "-c", "grep -q change file.txt"]);
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        assert!(matches!(result.outcome, AgentOutcome::Succeeded { .. }));
        assert_eq!(result.attempts_used, 1);
        assert_eq!(result.attempts_this_run, 1);
        cleanup(ws);
    }

    #[tokio::test]
    async fn push_failure_is_terminal_and_not_retried() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let cfg = config_with(
            &[
                "sh",
                "-c",
                "echo change >> file.txt && git add file.txt && git commit -qm fix",
            ],
            3,
        );
        let sandbox = custom_sandbox();
        std::fs::remove_dir_all(&fx.bare).unwrap();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        assert_eq!(result.attempts_used, 1);
        assert_eq!(result.attempts_this_run, 1);
        match result.outcome {
            AgentOutcome::Failed { last_error } => {
                assert!(last_error.contains("push"), "{last_error}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
        cleanup(ws);
    }

    #[tokio::test]
    async fn prior_attempts_at_limit_runs_no_attempts() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        // This command would succeed if it ever ran.
        let cfg = config_with(
            &[
                "sh",
                "-c",
                "echo change >> file.txt && git add file.txt && git commit -qm fix",
            ],
            2,
        );
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 2).await;

        assert_eq!(
            result,
            AgentResult {
                outcome: AgentOutcome::Failed {
                    last_error: "no attempts remaining".to_string()
                },
                attempts_used: 2,
                attempts_this_run: 0,
            }
        );
        assert_eq!(fx.bare_ref(&fx.branch), fx.head_oid);
        cleanup(ws);
    }

    #[tokio::test]
    async fn prior_attempts_resumes_numbering_and_counts_this_run() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        // No `{prompt}` token: the prompt arrives on stdin and is committed so
        // the test can inspect it afterwards.
        let cfg = config_with(
            &[
                "sh",
                "-c",
                "cat > prompt.txt && git add prompt.txt && git commit -qm fix",
            ],
            2,
        );
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 1).await;

        let local_head = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_eq!(
            result,
            AgentResult {
                outcome: AgentOutcome::Succeeded {
                    new_head: local_head.clone()
                },
                attempts_used: 2,
                attempts_this_run: 1,
            }
        );
        assert_eq!(fx.bare_ref(&fx.branch), local_head);
        let prompt = std::fs::read_to_string(ws.path().join("prompt.txt")).unwrap();
        assert!(prompt.contains("Attempt 2."), "{prompt}");
        assert!(!prompt.contains("Attempt 1."), "{prompt}");
        cleanup(ws);
    }

    #[tokio::test]
    async fn failed_attempt_feedback_reaches_the_next_prompt() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        // Commit the prompt on every attempt; verification fails once (while
        // creating .verified), then passes.
        let mut cfg = config_with(
            &[
                "sh",
                "-c",
                "cat > prompt.txt && echo change >> file.txt && git add prompt.txt file.txt && git commit -qm fix",
            ],
            2,
        );
        cfg.agent.verify_command = strings(&[
            "sh",
            "-c",
            "test -f .verified || { touch .verified; exit 1; }",
        ]);
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        let local_head = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_eq!(
            result,
            AgentResult {
                outcome: AgentOutcome::Succeeded {
                    new_head: local_head.clone()
                },
                attempts_used: 2,
                attempts_this_run: 2,
            }
        );
        let prompt = std::fs::read_to_string(ws.path().join("prompt.txt")).unwrap();
        assert!(
            prompt.contains("Attempt 1 failed: verification command exited with code Some(1)"),
            "{prompt}"
        );
        cleanup(ws);
    }

    #[tokio::test]
    async fn agent_timeout_is_reported_and_retried() {
        let fx = Fixture::new();
        let ws = fx.clone().await;
        let mut cfg = config_with(&["sh", "-c", "sleep 5"], 1);
        cfg.agent.timeout_secs = 1;
        let sandbox = custom_sandbox();

        let result = run_attempts(&ws, &fx.pr(), &cfg, &sandbox, "", None, 0).await;

        assert_eq!(result.attempts_used, 1);
        match result.outcome {
            AgentOutcome::Failed { last_error } => {
                assert!(last_error.contains("agent timed out"), "{last_error}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
        cleanup(ws);
    }

    #[test]
    fn load_instructions_prefers_inline_then_file_then_none() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("agent.md"), "from file\n").unwrap();

        let mut cfg = Config {
            agent: AgentConfig {
                instructions_file: Some(PathBuf::from("agent.md")),
                ..AgentConfig::default()
            },
            config_dir: tmp.path().to_path_buf(),
            ..Config::default()
        };
        assert_eq!(load_instructions(&cfg).as_deref(), Some("from file\n"));

        cfg.agent.instructions = Some("inline rules".to_string());
        assert_eq!(load_instructions(&cfg).as_deref(), Some("inline rules"));

        // Blank inline instructions fall through to the file.
        cfg.agent.instructions = Some("  \n\t ".to_string());
        assert_eq!(load_instructions(&cfg).as_deref(), Some("from file\n"));

        // No inline and no file.
        cfg.agent.instructions = None;
        cfg.agent.instructions_file = None;
        assert_eq!(load_instructions(&cfg), None);

        // Inline only.
        cfg.agent.instructions = Some("only inline".to_string());
        assert_eq!(load_instructions(&cfg).as_deref(), Some("only inline"));

        // Missing file: treated as no instructions.
        cfg.agent.instructions = None;
        cfg.agent.instructions_file = Some(PathBuf::from("missing.md"));
        assert_eq!(load_instructions(&cfg), None);
    }

    #[test]
    fn output_tail_keeps_last_2000_chars_of_stderr_then_stdout() {
        assert_eq!(output_tail("", "  \n"), None);
        assert_eq!(output_tail("out", ""), Some("out".to_string()));
        assert_eq!(output_tail("", "err\n"), Some("err".to_string()));
        assert_eq!(output_tail("out\n", "err\n"), Some("err\nout".to_string()));

        let stdout = "o".repeat(3000);
        let stderr = "e".repeat(3000);
        let tail = output_tail(&stdout, &stderr).unwrap();
        assert_eq!(tail.chars().count(), 2000);
        assert_eq!(tail, "o".repeat(2000));

        let tail = output_tail("o".repeat(500).as_str(), "e".repeat(3000).as_str()).unwrap();
        assert_eq!(tail.chars().count(), 2000);
        assert!(tail.ends_with(&"o".repeat(500)));

        let out = CommandOutput {
            exit_code: Some(1),
            success: false,
            timed_out: false,
            stdout: "".to_string(),
            stderr: "boom".to_string(),
        };
        assert_eq!(
            with_output_tail("agent exited with code Some(1)", &out),
            "agent exited with code Some(1)\nboom"
        );
    }
}
