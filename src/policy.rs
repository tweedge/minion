use std::fmt::Write as _;

use crate::config::{AgentTrigger, Config};
use crate::github::{CheckContext, PullRequest};

/// Normalize a login for comparison: trim, lowercase, and strip a trailing
/// `[bot]` suffix so `dependabot[bot]` matches `dependabot`.
fn normalize_login(login: &str) -> String {
    let lowered = login.trim().to_lowercase();
    lowered
        .strip_suffix("[bot]")
        .unwrap_or(&lowered)
        .trim()
        .to_string()
}

pub fn is_author_allowed(login: &str, allow: &[String]) -> bool {
    let normalized = normalize_login(login);
    allow
        .iter()
        .any(|entry| normalize_login(entry) == normalized)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckTally {
    pub passed: Vec<String>,
    pub failed: Vec<String>,
    pub pending: Vec<String>,
}

pub fn tally_checks(pr: &PullRequest) -> CheckTally {
    let mut tally = CheckTally::default();
    for check in &pr.checks {
        match check {
            CheckContext::CheckRun {
                name,
                status,
                conclusion,
                ..
            } => match status.as_deref() {
                Some("COMPLETED") => {
                    if matches!(
                        conclusion.as_deref(),
                        Some("SUCCESS" | "NEUTRAL" | "SKIPPED")
                    ) {
                        tally.passed.push(name.clone());
                    } else {
                        // FAILURE, TIMED_OUT, CANCELLED, ACTION_REQUIRED,
                        // STARTUP_FAILURE, STALE, or a missing/unknown conclusion.
                        tally.failed.push(name.clone());
                    }
                }
                _ => tally.pending.push(name.clone()),
            },
            CheckContext::Status { context, state, .. } => match state.as_str() {
                "SUCCESS" => tally.passed.push(context.clone()),
                "FAILURE" | "ERROR" => tally.failed.push(context.clone()),
                _ => tally.pending.push(context.clone()),
            },
        }
    }
    tally
}

/// True when at least one check passed and none failed or are still pending.
pub fn check_tally_ok(tally: &CheckTally) -> bool {
    !tally.passed.is_empty() && tally.failed.is_empty() && tally.pending.is_empty()
}

/// True when the pull request shows a problem an agent could fix: failed
/// checks, merge conflicts, or a dirty/behind branch.
pub fn needs_work(pr: &PullRequest, tally: &CheckTally) -> bool {
    !tally.failed.is_empty()
        || pr.mergeable.as_deref() == Some("CONFLICTING")
        || matches!(pr.merge_state_status.as_deref(), Some("DIRTY" | "BEHIND"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Merge,
    Agent,
    Skip(String),
    Wait(String),
}

pub fn decide(pr: &PullRequest, cfg: &Config) -> Decision {
    // 1. Drafts are never touched.
    if pr.is_draft {
        return Decision::Skip("draft".to_string());
    }

    // 2. Only trusted authors are considered at all.
    if !is_author_allowed(&pr.author_login, &cfg.github.trusted_authors) {
        return Decision::Skip("untrusted author".to_string());
    }

    let tally = tally_checks(pr);

    // 3. Merge eligibility.
    let merge_candidate =
        cfg.auto_merge.enabled && is_author_allowed(&pr.author_login, cfg.merge_authors());
    let checks_green = !cfg.auto_merge.require_all_checks || check_tally_ok(&tally);
    let within_file_limit = cfg.auto_merge.max_changed_files == 0
        || pr.changed_files <= cfg.auto_merge.max_changed_files;

    // 4. Merge when clean, green, and small enough. If mergeability is still
    // unknown, wait for GitHub to compute it before deciding anything else.
    if merge_candidate {
        if pr.merge_state_status.as_deref() == Some("CLEAN") && checks_green && within_file_limit {
            return Decision::Merge;
        }
        if pr.mergeable.as_deref() == Some("MERGEABLE")
            && checks_green
            && matches!(pr.merge_state_status.as_deref(), None | Some("UNKNOWN"))
        {
            return Decision::Wait("mergeability unknown".to_string());
        }
        // Not merge-eligible right now (red or pending checks, conflicts, a
        // BLOCKED/DIRTY/BEHIND merge state, or too many changed files). Fall
        // through to the agent path instead of skipping, so an agent can try
        // to fix the PR.
    }

    // 5. Agent path.
    if !cfg.agent.enabled {
        if merge_candidate {
            return Decision::Skip(merge_ineligible_reason(pr, &tally, cfg));
        }
        return Decision::Skip("auto-merge disabled".to_string());
    }
    if pr.is_cross_repository {
        return Decision::Skip("fork pull request".to_string());
    }
    if !tally.pending.is_empty() {
        return Decision::Wait("checks pending".to_string());
    }

    // 6-7. Trigger decides whether there is work worth running an agent for.
    let work = needs_work(pr, &tally);
    match cfg.agent.trigger {
        AgentTrigger::All => Decision::Agent,
        AgentTrigger::CiFailed => {
            if work {
                Decision::Agent
            } else {
                Decision::Skip("nothing to do".to_string())
            }
        }
    }
}

fn merge_ineligible_reason(pr: &PullRequest, tally: &CheckTally, cfg: &Config) -> String {
    let merge_state = pr.merge_state_status.as_deref().unwrap_or("unknown");
    let mut reason = format!(
        "not merge-eligible: merge state {merge_state}, checks {} passed, {} failed, {} pending",
        tally.passed.len(),
        tally.failed.len(),
        tally.pending.len()
    );
    if cfg.auto_merge.max_changed_files > 0 && pr.changed_files > cfg.auto_merge.max_changed_files {
        let _ = write!(
            reason,
            ", {} changed files exceeds limit {}",
            pr.changed_files, cfg.auto_merge.max_changed_files
        );
    }
    reason
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, AutoMergeConfig, GithubConfig};
    use crate::github::CheckContext;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn check_run(name: &str, status: Option<&str>, conclusion: Option<&str>) -> CheckContext {
        CheckContext::CheckRun {
            name: name.to_string(),
            status: status.map(str::to_string),
            conclusion: conclusion.map(str::to_string),
            details_url: None,
        }
    }

    fn status_context(context: &str, state: &str) -> CheckContext {
        CheckContext::Status {
            context: context.to_string(),
            state: state.to_string(),
            target_url: None,
        }
    }

    fn fixture() -> PullRequest {
        PullRequest {
            repo: "tweedge/goodbar".to_string(),
            number: 12,
            title: "Bump foo from 1.0.0 to 2.0.0".to_string(),
            url: "https://github.com/tweedge/goodbar/pull/12".to_string(),
            author_login: "dependabot".to_string(),
            author_is_bot: true,
            is_draft: false,
            head_ref: "dependabot/cargo/foo-2.0.0".to_string(),
            head_oid: "abc123def456".to_string(),
            base_ref: "main".to_string(),
            is_cross_repository: false,
            mergeable: Some("MERGEABLE".to_string()),
            merge_state_status: Some("CLEAN".to_string()),
            changed_files: 2,
            checks: vec![check_run("build", Some("COMPLETED"), Some("SUCCESS"))],
            rollup_state: Some("SUCCESS".to_string()),
        }
    }

    fn config() -> Config {
        Config {
            github: GithubConfig {
                trusted_authors: strings(&["dependabot[bot]", "tweedge"]),
                ..GithubConfig::default()
            },
            auto_merge: AutoMergeConfig {
                enabled: true,
                ..AutoMergeConfig::default()
            },
            agent: AgentConfig {
                enabled: true,
                ..AgentConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn author_matching_normalizes_case_whitespace_and_bot_suffix() {
        let allow = strings(&["dependabot[bot]", "Tweedge", " renovate[BOT] "]);

        assert!(is_author_allowed("dependabot", &allow));
        assert!(is_author_allowed("Dependabot[bot]", &allow));
        assert!(is_author_allowed("  DEPENDABOT  ", &allow));
        assert!(is_author_allowed("tweedge", &allow));
        assert!(is_author_allowed("TWEEDGE[bot]", &allow));
        assert!(is_author_allowed("renovate", &allow));
        assert!(is_author_allowed("Renovate", &allow));
        assert!(!is_author_allowed("tweedge-bot", &allow));
        assert!(!is_author_allowed("someone-else", &allow));
        assert!(!is_author_allowed("dependabot", &[]));
        assert!(is_author_allowed(
            "dependabot[bot]",
            &strings(&["dependabot"])
        ));
    }

    #[test]
    fn tally_checks_classifies_completed_check_runs() {
        let pr = PullRequest {
            checks: vec![
                check_run("success", Some("COMPLETED"), Some("SUCCESS")),
                check_run("neutral", Some("COMPLETED"), Some("NEUTRAL")),
                check_run("skipped", Some("COMPLETED"), Some("SKIPPED")),
                check_run("failure", Some("COMPLETED"), Some("FAILURE")),
                check_run("timed-out", Some("COMPLETED"), Some("TIMED_OUT")),
                check_run("cancelled", Some("COMPLETED"), Some("CANCELLED")),
                check_run(
                    "action-required",
                    Some("COMPLETED"),
                    Some("ACTION_REQUIRED"),
                ),
                check_run(
                    "startup-failure",
                    Some("COMPLETED"),
                    Some("STARTUP_FAILURE"),
                ),
                check_run("stale", Some("COMPLETED"), Some("STALE")),
                check_run("missing-conclusion", Some("COMPLETED"), None),
                check_run(
                    "other-conclusion",
                    Some("COMPLETED"),
                    Some("SOMETHING_ELSE"),
                ),
            ],
            ..fixture()
        };

        assert_eq!(
            tally_checks(&pr),
            CheckTally {
                passed: strings(&["success", "neutral", "skipped"]),
                failed: strings(&[
                    "failure",
                    "timed-out",
                    "cancelled",
                    "action-required",
                    "startup-failure",
                    "stale",
                    "missing-conclusion",
                    "other-conclusion",
                ]),
                pending: vec![],
            }
        );
    }

    #[test]
    fn tally_checks_treats_incomplete_and_lowercase_check_runs_as_pending() {
        let pr = PullRequest {
            checks: vec![
                check_run("queued", Some("QUEUED"), None),
                check_run("in-progress", Some("IN_PROGRESS"), None),
                check_run("waiting", Some("WAITING"), Some("SUCCESS")),
                check_run("no-status", None, None),
                check_run("lowercase-status", Some("completed"), Some("SUCCESS")),
            ],
            ..fixture()
        };

        assert_eq!(
            tally_checks(&pr),
            CheckTally {
                passed: vec![],
                failed: vec![],
                pending: strings(&[
                    "queued",
                    "in-progress",
                    "waiting",
                    "no-status",
                    "lowercase-status",
                ]),
            }
        );
    }

    #[test]
    fn tally_checks_classifies_status_contexts() {
        let pr = PullRequest {
            checks: vec![
                status_context("ci/ok", "SUCCESS"),
                status_context("ci/failure", "FAILURE"),
                status_context("ci/error", "ERROR"),
                status_context("ci/pending", "PENDING"),
                status_context("ci/expected", "EXPECTED"),
                status_context("ci/lowercase", "success"),
                status_context("ci/other", "WHATEVER"),
            ],
            ..fixture()
        };

        assert_eq!(
            tally_checks(&pr),
            CheckTally {
                passed: strings(&["ci/ok"]),
                failed: strings(&["ci/failure", "ci/error"]),
                pending: strings(&["ci/pending", "ci/expected", "ci/lowercase", "ci/other",]),
            }
        );
    }

    #[test]
    fn check_tally_ok_requires_a_pass_and_no_failures_or_pending() {
        let ok = CheckTally {
            passed: strings(&["build"]),
            failed: vec![],
            pending: vec![],
        };
        assert!(check_tally_ok(&ok));
        assert!(!check_tally_ok(&CheckTally::default()));
        assert!(!check_tally_ok(&CheckTally {
            failed: strings(&["test"]),
            ..ok.clone()
        }));
        assert!(!check_tally_ok(&CheckTally {
            pending: strings(&["lint"]),
            ..ok
        }));
    }

    #[test]
    fn needs_work_detects_failed_checks_conflicts_dirty_and_behind() {
        let clean = fixture();
        let tally = tally_checks(&clean);
        assert!(!needs_work(&clean, &tally));

        let failed_tally = CheckTally {
            failed: strings(&["test"]),
            ..CheckTally::default()
        };
        assert!(needs_work(&clean, &failed_tally));

        let pending_tally = CheckTally {
            pending: strings(&["test"]),
            ..CheckTally::default()
        };
        assert!(!needs_work(&clean, &pending_tally));

        let conflicting = PullRequest {
            mergeable: Some("CONFLICTING".to_string()),
            ..fixture()
        };
        assert!(needs_work(&conflicting, &tally));

        let dirty = PullRequest {
            merge_state_status: Some("DIRTY".to_string()),
            ..fixture()
        };
        assert!(needs_work(&dirty, &tally));

        let behind = PullRequest {
            merge_state_status: Some("BEHIND".to_string()),
            ..fixture()
        };
        assert!(needs_work(&behind, &tally));

        let blocked = PullRequest {
            merge_state_status: Some("BLOCKED".to_string()),
            ..fixture()
        };
        assert!(!needs_work(&blocked, &tally));
    }

    #[test]
    fn draft_is_skipped_before_anything_else() {
        let pr = PullRequest {
            is_draft: true,
            author_login: "stranger".to_string(),
            ..fixture()
        };
        assert_eq!(decide(&pr, &config()), Decision::Skip("draft".to_string()));
    }

    #[test]
    fn untrusted_author_is_skipped() {
        let pr = PullRequest {
            author_login: "stranger".to_string(),
            ..fixture()
        };
        assert_eq!(
            decide(&pr, &config()),
            Decision::Skip("untrusted author".to_string())
        );
    }

    #[test]
    fn untrusted_author_is_skipped_even_when_listed_for_auto_merge() {
        let pr = PullRequest {
            author_login: "stranger".to_string(),
            ..fixture()
        };
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: true,
                authors: strings(&["stranger"]),
                ..AutoMergeConfig::default()
            },
            ..config()
        };
        assert_eq!(
            decide(&pr, &cfg),
            Decision::Skip("untrusted author".to_string())
        );
    }

    #[test]
    fn clean_green_pr_is_merged() {
        assert_eq!(decide(&fixture(), &config()), Decision::Merge);
    }

    #[test]
    fn auto_merge_disabled_is_skipped_when_agent_is_disabled() {
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: false,
                ..AutoMergeConfig::default()
            },
            agent: AgentConfig {
                enabled: false,
                ..AgentConfig::default()
            },
            ..config()
        };
        assert_eq!(
            decide(&fixture(), &cfg),
            Decision::Skip("auto-merge disabled".to_string())
        );
    }

    #[test]
    fn red_merge_candidate_falls_through_to_agent_when_trigger_is_ci_failed() {
        let pr = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            // Keep merge_state_status CLEAN so the red check itself blocks merging.
            ..fixture()
        };
        assert_eq!(decide(&pr, &config()), Decision::Agent);
    }

    #[test]
    fn red_merge_candidate_falls_through_to_agent_when_trigger_is_all() {
        let pr = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            merge_state_status: Some("UNSTABLE".to_string()),
            ..fixture()
        };
        let cfg = Config {
            agent: AgentConfig {
                enabled: true,
                trigger: AgentTrigger::All,
                ..AgentConfig::default()
            },
            ..config()
        };
        assert_eq!(decide(&pr, &cfg), Decision::Agent);
    }

    #[test]
    fn red_merge_candidate_is_skipped_with_reason_when_agent_is_disabled() {
        let pr = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            merge_state_status: Some("UNSTABLE".to_string()),
            ..fixture()
        };
        let cfg = Config {
            agent: AgentConfig {
                enabled: false,
                ..AgentConfig::default()
            },
            ..config()
        };
        match decide(&pr, &cfg) {
            Decision::Skip(reason) => {
                assert!(reason.contains("not merge-eligible"), "{reason}");
                assert!(reason.contains("UNSTABLE"), "{reason}");
                assert!(reason.contains("1 failed"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
    }

    #[test]
    fn unknown_mergeability_waits_for_merge_candidate() {
        for state in [Some("UNKNOWN"), None] {
            let pr = PullRequest {
                merge_state_status: state.map(str::to_string),
                ..fixture()
            };
            assert_eq!(
                decide(&pr, &config()),
                Decision::Wait("mergeability unknown".to_string())
            );
        }
    }

    #[test]
    fn blocked_merge_state_with_agent_disabled_skips_with_merge_state_in_reason() {
        let pr = PullRequest {
            merge_state_status: Some("BLOCKED".to_string()),
            ..fixture()
        };
        let cfg = Config {
            agent: AgentConfig {
                enabled: false,
                ..AgentConfig::default()
            },
            ..config()
        };
        match decide(&pr, &cfg) {
            Decision::Skip(reason) => {
                assert!(reason.contains("not merge-eligible"), "{reason}");
                assert!(reason.contains("BLOCKED"), "{reason}");
                assert!(reason.contains("1 passed"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
    }

    #[test]
    fn blocked_merge_state_falls_through_to_agent_path() {
        let pr = PullRequest {
            merge_state_status: Some("BLOCKED".to_string()),
            ..fixture()
        };
        assert_eq!(
            decide(&pr, &config()),
            Decision::Skip("nothing to do".to_string())
        );

        let cfg = Config {
            agent: AgentConfig {
                enabled: true,
                trigger: AgentTrigger::All,
                ..AgentConfig::default()
            },
            ..config()
        };
        assert_eq!(decide(&pr, &cfg), Decision::Agent);
    }

    #[test]
    fn fork_pull_request_is_skipped_before_pending_checks() {
        let pr = PullRequest {
            is_cross_repository: true,
            checks: vec![check_run("build", Some("IN_PROGRESS"), None)],
            merge_state_status: Some("CLEAN".to_string()),
            ..fixture()
        };
        assert_eq!(
            decide(&pr, &config()),
            Decision::Skip("fork pull request".to_string())
        );
    }

    #[test]
    fn pending_checks_wait_for_both_triggers() {
        let pr = PullRequest {
            checks: vec![
                check_run("build", Some("COMPLETED"), Some("SUCCESS")),
                check_run("test", Some("IN_PROGRESS"), None),
            ],
            ..fixture()
        };
        assert_eq!(
            decide(&pr, &config()),
            Decision::Wait("checks pending".to_string())
        );

        let cfg = Config {
            agent: AgentConfig {
                enabled: true,
                trigger: AgentTrigger::All,
                ..AgentConfig::default()
            },
            ..config()
        };
        assert_eq!(
            decide(&pr, &cfg),
            Decision::Wait("checks pending".to_string())
        );
    }

    #[test]
    fn green_pr_runs_agent_only_for_all_trigger() {
        // Auto-merge is off, so the PR reaches the agent path.
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: false,
                ..AutoMergeConfig::default()
            },
            ..config()
        };
        let pr = fixture();
        assert_eq!(
            decide(&pr, &cfg),
            Decision::Skip("nothing to do".to_string())
        );

        let all_cfg = Config {
            agent: AgentConfig {
                enabled: true,
                trigger: AgentTrigger::All,
                ..AgentConfig::default()
            },
            ..cfg
        };
        assert_eq!(decide(&pr, &all_cfg), Decision::Agent);
    }

    #[test]
    fn max_changed_files_boundary_is_inclusive() {
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: true,
                max_changed_files: 5,
                ..AutoMergeConfig::default()
            },
            ..config()
        };

        let at_limit = PullRequest {
            changed_files: 5,
            ..fixture()
        };
        assert_eq!(decide(&at_limit, &cfg), Decision::Merge);

        let over_limit = PullRequest {
            changed_files: 6,
            ..fixture()
        };

        let disabled_cfg = Config {
            agent: AgentConfig {
                enabled: false,
                ..AgentConfig::default()
            },
            ..cfg.clone()
        };
        match decide(&over_limit, &disabled_cfg) {
            Decision::Skip(reason) => {
                assert!(reason.contains("6 changed files"), "{reason}");
                assert!(reason.contains("limit 5"), "{reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }

        assert_eq!(
            decide(&over_limit, &cfg),
            Decision::Skip("nothing to do".to_string())
        );

        let all_cfg = Config {
            agent: AgentConfig {
                enabled: true,
                trigger: AgentTrigger::All,
                ..AgentConfig::default()
            },
            ..cfg
        };
        assert_eq!(decide(&over_limit, &all_cfg), Decision::Agent);
    }

    #[test]
    fn zero_max_changed_files_means_no_limit() {
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: true,
                max_changed_files: 0,
                ..AutoMergeConfig::default()
            },
            ..config()
        };
        let pr = PullRequest {
            changed_files: 5000,
            ..fixture()
        };
        assert_eq!(decide(&pr, &cfg), Decision::Merge);
    }

    #[test]
    fn require_all_checks_true_needs_at_least_one_passing_check() {
        let no_checks = PullRequest {
            checks: vec![],
            rollup_state: None,
            ..fixture()
        };
        assert_eq!(
            decide(&no_checks, &config()),
            Decision::Skip("nothing to do".to_string())
        );

        let pending = PullRequest {
            checks: vec![check_run("build", Some("IN_PROGRESS"), None)],
            ..fixture()
        };
        assert_eq!(
            decide(&pending, &config()),
            Decision::Wait("checks pending".to_string())
        );
    }

    #[test]
    fn require_all_checks_false_merges_without_green_checks() {
        let cfg = Config {
            auto_merge: AutoMergeConfig {
                enabled: true,
                require_all_checks: false,
                ..AutoMergeConfig::default()
            },
            ..config()
        };

        let no_checks = PullRequest {
            checks: vec![],
            rollup_state: None,
            ..fixture()
        };
        assert_eq!(decide(&no_checks, &cfg), Decision::Merge);

        let failed_checks = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            ..fixture()
        };
        assert_eq!(decide(&failed_checks, &cfg), Decision::Merge);

        let unknown_with_failed = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            merge_state_status: Some("UNKNOWN".to_string()),
            ..fixture()
        };
        assert_eq!(
            decide(&unknown_with_failed, &cfg),
            Decision::Wait("mergeability unknown".to_string())
        );
    }

    #[test]
    fn auto_merge_authors_subset_restricts_merge_but_allows_agent_path() {
        let cfg = Config {
            github: GithubConfig {
                trusted_authors: strings(&["dependabot[bot]", "tweedge"]),
                ..GithubConfig::default()
            },
            auto_merge: AutoMergeConfig {
                enabled: true,
                authors: strings(&["tweedge"]),
                ..AutoMergeConfig::default()
            },
            agent: AgentConfig {
                enabled: true,
                ..AgentConfig::default()
            },
            ..Config::default()
        };

        // dependabot is trusted and green, but not allowed to auto-merge.
        let dependabot_green = fixture();
        assert_eq!(
            decide(&dependabot_green, &cfg),
            Decision::Skip("nothing to do".to_string())
        );

        // With a failing check, dependabot still reaches the agent path.
        let dependabot_red = PullRequest {
            checks: vec![check_run("test", Some("COMPLETED"), Some("FAILURE"))],
            merge_state_status: Some("UNSTABLE".to_string()),
            ..fixture()
        };
        assert_eq!(decide(&dependabot_red, &cfg), Decision::Agent);

        // tweedge is in auto_merge.authors and merges when clean and green.
        let tweedge_green = PullRequest {
            author_login: "tweedge".to_string(),
            author_is_bot: false,
            ..fixture()
        };
        assert_eq!(decide(&tweedge_green, &cfg), Decision::Merge);
    }
}
