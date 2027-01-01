use std::fmt;

use anyhow::{Context, Result};

use crate::agent::{self, AgentOutcome};
use crate::config::Config;
use crate::github::{Github, PullRequest};
use crate::policy::{Decision, decide};
use crate::sandbox::Sandbox;
use crate::state::{self, PrRecord, PrStatus, StateStore, unix_now};
use crate::workspace::{self, CloneOptions};

pub struct Engine {
    cfg: Config,
    gh: Github,
    state: StateStore,
    sandbox: Sandbox,
    token: String,
    /// Model API key for the built-in agent, read at startup; kept on the
    /// host and never passed into a microVM.
    model_api_key: Option<String>,
    dry_run: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RunSummary {
    pub repos: usize,
    pub prs: usize,
    pub merged: usize,
    pub agent_succeeded: usize,
    pub escalated: usize,
    pub skipped: usize,
    pub errors: usize,
}

impl fmt::Display for RunSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "repos={} prs={} merged={} agent_succeeded={} escalated={} skipped={} errors={}",
            self.repos,
            self.prs,
            self.merged,
            self.agent_succeeded,
            self.escalated,
            self.skipped,
            self.errors
        )
    }
}

impl RunSummary {
    /// One-line summary, prefixed with `dry-run: ` for dry-run passes.
    pub fn summary_line(&self, dry_run: bool) -> String {
        if dry_run {
            format!("dry-run: {self}")
        } else {
            self.to_string()
        }
    }
}

impl Engine {
    pub fn new(
        cfg: Config,
        gh: Github,
        state: StateStore,
        sandbox: Sandbox,
        token: String,
        model_api_key: Option<String>,
        dry_run: bool,
    ) -> Engine {
        Engine {
            cfg,
            gh,
            state,
            sandbox,
            token,
            model_api_key,
            dry_run,
        }
    }

    pub async fn run_once(&mut self) -> Result<RunSummary> {
        if !self.dry_run {
            match state::sweep_work_dir(&self.state.work_dir()) {
                Ok(0) => {}
                Ok(count) => println!("swept {count} stale workspace(s)"),
                Err(err) => eprintln!("failed to sweep work directory: {err:#}"),
            }
        }

        let repos = self
            .gh
            .resolve_repositories(&self.cfg.github)
            .await
            .context("failed to resolve repositories")?;

        let mut summary = RunSummary {
            repos: repos.len(),
            ..RunSummary::default()
        };

        for repo in &repos {
            let prs = match self.gh.list_open_prs(repo).await {
                Ok(prs) => prs,
                Err(err) => {
                    eprintln!("failed to list pull requests for {repo}: {err:#}");
                    summary.errors += 1;
                    continue;
                }
            };
            summary.prs += prs.len();
            for pr in prs {
                self.process_pr(&pr, &mut summary).await;
            }
        }

        println!("{}", summary.summary_line(self.dry_run));
        Ok(summary)
    }

    async fn process_pr(&mut self, pr: &PullRequest, summary: &mut RunSummary) {
        let key = format!("{}#{}", pr.repo, pr.number);
        match decide(pr, &self.cfg) {
            Decision::Skip(reason) => {
                summary.skipped += 1;
                if reason != "untrusted author" {
                    println!("skip {key}: {reason}");
                }
            }
            Decision::Wait(reason) => {
                summary.skipped += 1;
                println!("wait {key}: {reason}");
            }
            Decision::Merge => self.handle_merge(pr, &key, summary).await,
            Decision::Agent => self.handle_agent(pr, &key, summary).await,
        }
    }

    async fn handle_merge(&mut self, pr: &PullRequest, key: &str, summary: &mut RunSummary) {
        if self.dry_run {
            println!("dry-run: would merge {key} ({})", pr.head_oid);
            return;
        }

        let outcome = self
            .gh
            .merge_pull_request(
                &pr.repo,
                pr.number,
                &pr.head_oid,
                self.cfg.auto_merge.merge_method.as_str(),
            )
            .await;

        match outcome {
            Ok(outcome) if outcome.merged => {
                let attempts = self
                    .state
                    .get(key)
                    .filter(|record| record.head_oid == pr.head_oid)
                    .map(|record| record.attempts)
                    .unwrap_or(0);
                let record = PrRecord {
                    status: PrStatus::Merged,
                    head_oid: pr.head_oid.clone(),
                    attempts,
                    last_error: None,
                    updated_at: unix_now(),
                };
                if let Err(err) = self.state.set(key, record) {
                    eprintln!("failed to record state for {key}: {err:#}");
                    summary.errors += 1;
                }
                println!("merged {key}");
                summary.merged += 1;
            }
            Ok(outcome) => {
                summary.errors += 1;
                eprintln!("merge refused {key}: {}", outcome.message);
            }
            Err(err) => {
                summary.errors += 1;
                eprintln!("merge failed {key}: {err:#}");
            }
        }
    }

    async fn handle_agent(&mut self, pr: &PullRequest, key: &str, summary: &mut RunSummary) {
        let max_attempts = self.cfg.agent.max_attempts;
        let existing = self
            .state
            .get(key)
            .filter(|record| record.head_oid == pr.head_oid)
            .cloned();
        let mut prior_attempts = 0;

        if let Some(record) = existing {
            match record.status {
                PrStatus::Merged => {
                    summary.skipped += 1;
                    println!("skip {key}: already merged");
                    return;
                }
                PrStatus::Escalated => {
                    summary.skipped += 1;
                    println!("skip {key}: already escalated");
                    return;
                }
                PrStatus::AgentSucceeded => {
                    if record.attempts >= max_attempts {
                        let record = PrRecord {
                            status: PrStatus::Escalated,
                            head_oid: record.head_oid,
                            attempts: record.attempts,
                            last_error: record
                                .last_error
                                .or_else(|| Some("attempts exhausted".to_string())),
                            updated_at: unix_now(),
                        };
                        if let Err(err) = self.state.set(key, record) {
                            eprintln!("failed to record state for {key}: {err:#}");
                            summary.errors += 1;
                        }
                        summary.escalated += 1;
                        println!("escalated {key}: attempts exhausted");
                        return;
                    }
                    prior_attempts = record.attempts;
                }
            }
        }

        if self.dry_run {
            println!("dry-run: would run agent for {key}");
            return;
        }

        let work_root = self.state.work_dir();
        let workspace = match workspace::clone_pr(&CloneOptions {
            work_root: &work_root,
            key,
            git_base_url: &self.cfg.github.git_base_url,
            repo: &pr.repo,
            head_ref: &pr.head_ref,
            head_oid: &pr.head_oid,
            token: &self.token,
        })
        .await
        {
            Ok(workspace) => workspace,
            Err(err) => {
                summary.errors += 1;
                eprintln!("clone failed {key}: {err:#}");
                return;
            }
        };

        let result = agent::run_attempts(
            &workspace,
            pr,
            &self.cfg,
            &self.sandbox,
            &self.token,
            self.model_api_key.as_deref(),
            prior_attempts,
        )
        .await;
        workspace::cleanup(workspace);

        match result.outcome {
            AgentOutcome::Succeeded { new_head } => {
                let record = PrRecord {
                    status: PrStatus::AgentSucceeded,
                    head_oid: new_head.clone(),
                    attempts: result.attempts_used,
                    last_error: None,
                    updated_at: unix_now(),
                };
                if let Err(err) = self.state.set(key, record) {
                    eprintln!("failed to record state for {key}: {err:#}");
                    summary.errors += 1;
                }
                summary.agent_succeeded += 1;
                println!(
                    "agent succeeded {key}: pushed {new_head} after {} attempt(s) (attempt {}/{max_attempts})",
                    result.attempts_this_run, result.attempts_used
                );
            }
            AgentOutcome::Failed { last_error } => {
                let record = PrRecord {
                    status: PrStatus::Escalated,
                    head_oid: pr.head_oid.clone(),
                    attempts: result.attempts_used,
                    last_error: Some(last_error.clone()),
                    updated_at: unix_now(),
                };
                if let Err(err) = self.state.set(key, record) {
                    eprintln!("failed to record state for {key}: {err:#}");
                    summary.errors += 1;
                }
                summary.escalated += 1;
                eprintln!("escalated {key}: {last_error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_line_formats_counts_and_dry_run_prefix() {
        let summary = RunSummary {
            repos: 3,
            prs: 5,
            merged: 1,
            agent_succeeded: 1,
            escalated: 1,
            skipped: 2,
            errors: 0,
        };
        let plain = "repos=3 prs=5 merged=1 agent_succeeded=1 escalated=1 skipped=2 errors=0";
        assert_eq!(summary.to_string(), plain);
        assert_eq!(summary.summary_line(false), plain);
        assert_eq!(summary.summary_line(true), format!("dry-run: {plain}"));
    }

    #[test]
    fn default_summary_is_all_zeroes() {
        assert_eq!(
            RunSummary::default().summary_line(false),
            "repos=0 prs=0 merged=0 agent_succeeded=0 escalated=0 skipped=0 errors=0"
        );
    }
}
