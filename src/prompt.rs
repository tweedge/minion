use std::fmt::Write as _;

use crate::github::PullRequest;
use crate::policy::{CheckTally, tally_checks};

pub fn build_prompt(
    pr: &PullRequest,
    instructions: Option<&str>,
    attempt: u32,
    previous_feedback: Option<&str>,
) -> String {
    let tally = tally_checks(pr);
    let mut prompt = String::new();

    let _ = writeln!(
        prompt,
        "You are in a throwaway clone of {} for pull request #{}. It is checked out on the pull request's head branch. Fix what is keeping it from being merged, then commit your changes on the current branch and leave the working tree clean.",
        pr.repo, pr.number
    );
    prompt.push('\n');

    prompt.push_str("Pull request:\n");
    let _ = writeln!(prompt, "Repository: {}", pr.repo);
    let _ = writeln!(prompt, "Number: {}", pr.number);
    let _ = writeln!(prompt, "URL: {}", pr.url);
    let _ = writeln!(prompt, "Title: {}", pr.title);
    let _ = writeln!(prompt, "Author: {}", pr.author_login);
    let _ = writeln!(prompt, "Head branch: {}", pr.head_ref);
    let _ = writeln!(prompt, "Base branch: {}", pr.base_ref);
    prompt.push('\n');

    let _ = writeln!(prompt, "What is failing: {}.", describe_failing(pr, &tally));
    prompt.push('\n');

    prompt.push_str("Rules:\n");
    prompt.push_str("- Work only inside the current directory.\n");
    prompt.push_str("- Make the smallest change that makes the failing checks pass.\n");
    prompt.push_str(
        "- Do not revert, downgrade, or replace the dependency update the pull request is for.\n",
    );
    prompt.push_str("- Do not disable or delete tests.\n");
    prompt.push_str("- Commit your work on the current branch.\n");
    prompt.push_str("- Do not push.\n");
    prompt.push_str("- Leave the working tree clean.\n");
    prompt.push('\n');

    let _ = writeln!(prompt, "Attempt {attempt}.");

    if let Some(instructions) = non_empty(instructions) {
        prompt.push('\n');
        prompt.push_str("Additional instructions:\n");
        prompt.push_str(instructions);
        prompt.push('\n');
    }

    if let Some(feedback) = non_empty(previous_feedback) {
        prompt.push('\n');
        prompt.push_str("Previous attempt feedback:\n");
        prompt.push_str(feedback);
        prompt.push('\n');
    }

    prompt
}

fn describe_failing(pr: &PullRequest, tally: &CheckTally) -> String {
    if !tally.failed.is_empty() {
        return format!("the following checks failed: {}", tally.failed.join(", "));
    }

    let conflicts = pr.mergeable.as_deref() == Some("CONFLICTING");
    let behind = pr.merge_state_status.as_deref() == Some("BEHIND");
    match (conflicts, behind) {
        (true, true) => "the pull request has merge conflicts with the base branch, and the branch is behind the base branch".to_string(),
        (true, false) => "the pull request has merge conflicts with the base branch".to_string(),
        (false, true) => "the branch is behind the base branch".to_string(),
        (false, false) => "checks are not failing".to_string(),
    }
}

fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::CheckContext;

    fn check_run(name: &str, status: &str, conclusion: Option<&str>) -> CheckContext {
        CheckContext::CheckRun {
            name: name.to_string(),
            status: Some(status.to_string()),
            conclusion: conclusion.map(str::to_string),
            details_url: None,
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
            checks: vec![check_run("build", "COMPLETED", Some("SUCCESS"))],
            rollup_state: Some("SUCCESS".to_string()),
        }
    }

    #[test]
    fn prompt_contains_pr_facts_failed_checks_rules_and_attempt() {
        let pr = PullRequest {
            checks: vec![
                check_run("build", "COMPLETED", Some("SUCCESS")),
                check_run("clippy", "COMPLETED", Some("FAILURE")),
                CheckContext::Status {
                    context: "ci/test".to_string(),
                    state: "FAILURE".to_string(),
                    target_url: None,
                },
            ],
            ..fixture()
        };

        let prompt = build_prompt(&pr, None, 2, None);

        assert!(
            prompt.contains("You are in a throwaway clone of tweedge/goodbar"),
            "{prompt}"
        );
        assert!(prompt.contains("Repository: tweedge/goodbar"), "{prompt}");
        assert!(prompt.contains("Number: 12"), "{prompt}");
        assert!(
            prompt.contains("URL: https://github.com/tweedge/goodbar/pull/12"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Title: Bump foo from 1.0.0 to 2.0.0"),
            "{prompt}"
        );
        assert!(prompt.contains("Author: dependabot"), "{prompt}");
        assert!(
            prompt.contains("Head branch: dependabot/cargo/foo-2.0.0"),
            "{prompt}"
        );
        assert!(prompt.contains("Base branch: main"), "{prompt}");
        assert!(
            prompt.contains("What is failing: the following checks failed: clippy, ci/test."),
            "{prompt}"
        );
        assert!(prompt.contains("Attempt 2."), "{prompt}");
        assert!(
            prompt.contains("- Work only inside the current directory."),
            "{prompt}"
        );
        assert!(
            prompt.contains("- Make the smallest change that makes the failing checks pass."),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "- Do not revert, downgrade, or replace the dependency update the pull request is for."
            ),
            "{prompt}"
        );
        assert!(
            prompt.contains("- Do not disable or delete tests."),
            "{prompt}"
        );
        assert!(
            prompt.contains("- Commit your work on the current branch."),
            "{prompt}"
        );
        assert!(prompt.contains("- Do not push."), "{prompt}");
        assert!(
            prompt.contains("- Leave the working tree clean."),
            "{prompt}"
        );
        assert!(!prompt.contains("Additional instructions:"), "{prompt}");
        assert!(!prompt.contains("Previous attempt feedback:"), "{prompt}");
    }

    #[test]
    fn prompt_mentions_merge_conflicts_and_behind_branch_when_no_checks_failed() {
        let conflicting = PullRequest {
            checks: vec![],
            rollup_state: None,
            mergeable: Some("CONFLICTING".to_string()),
            merge_state_status: Some("DIRTY".to_string()),
            ..fixture()
        };
        let prompt = build_prompt(&conflicting, None, 1, None);
        assert!(
            prompt.contains(
                "What is failing: the pull request has merge conflicts with the base branch."
            ),
            "{prompt}"
        );
        assert!(!prompt.contains("branch is behind"), "{prompt}");
        assert!(!prompt.contains("checks are not failing"), "{prompt}");

        let behind = PullRequest {
            checks: vec![],
            rollup_state: None,
            mergeable: Some("MERGEABLE".to_string()),
            merge_state_status: Some("BEHIND".to_string()),
            ..fixture()
        };
        let prompt = build_prompt(&behind, None, 1, None);
        assert!(
            prompt.contains("What is failing: the branch is behind the base branch."),
            "{prompt}"
        );
        assert!(!prompt.contains("merge conflicts"), "{prompt}");

        let both = PullRequest {
            checks: vec![],
            rollup_state: None,
            mergeable: Some("CONFLICTING".to_string()),
            merge_state_status: Some("BEHIND".to_string()),
            ..fixture()
        };
        let prompt = build_prompt(&both, None, 1, None);
        assert!(prompt.contains("merge conflicts"), "{prompt}");
        assert!(prompt.contains("branch is behind"), "{prompt}");
    }

    #[test]
    fn prompt_says_checks_are_not_failing_or_lists_failed_checks() {
        let green = build_prompt(&fixture(), None, 1, None);
        assert!(
            green.contains("What is failing: checks are not failing."),
            "{green}"
        );
        assert!(!green.contains("merge conflicts"), "{green}");
        assert!(!green.contains("branch is behind"), "{green}");

        let red = PullRequest {
            checks: vec![check_run("unit-tests", "COMPLETED", Some("FAILURE"))],
            mergeable: Some("CONFLICTING".to_string()),
            merge_state_status: Some("BEHIND".to_string()),
            ..fixture()
        };
        let red_prompt = build_prompt(&red, None, 1, None);
        assert!(
            red_prompt.contains("What is failing: the following checks failed: unit-tests."),
            "{red_prompt}"
        );
        // Failing checks take precedence over merge conflicts and a behind branch.
        assert!(!red_prompt.contains("merge conflicts"), "{red_prompt}");
        assert!(!red_prompt.contains("branch is behind"), "{red_prompt}");
    }

    #[test]
    fn prompt_includes_user_instructions_only_when_non_empty() {
        let pr = fixture();
        let without = build_prompt(&pr, None, 1, None);
        assert!(!without.contains("Additional instructions:"), "{without}");

        let whitespace = build_prompt(&pr, Some("  \n\t "), 1, None);
        assert_eq!(without, whitespace);

        let with = build_prompt(&pr, Some("Run the formatter before committing."), 1, None);
        assert!(
            with.contains("Additional instructions:\nRun the formatter before committing."),
            "{with}"
        );
    }

    #[test]
    fn prompt_includes_previous_feedback_only_when_non_empty() {
        let pr = fixture();
        let without = build_prompt(&pr, None, 1, None);
        assert!(!without.contains("Previous attempt feedback:"), "{without}");

        let whitespace = build_prompt(&pr, None, 1, Some("   "));
        assert_eq!(without, whitespace);

        let with = build_prompt(
            &pr,
            None,
            2,
            Some("The verify command failed: no new commit."),
        );
        assert!(
            with.contains("Previous attempt feedback:\nThe verify command failed: no new commit."),
            "{with}"
        );
        assert!(with.contains("Attempt 2."), "{with}");
    }

    #[test]
    fn prompt_is_deterministic() {
        let pr = PullRequest {
            checks: vec![check_run("lint", "COMPLETED", Some("FAILURE"))],
            ..fixture()
        };
        let first = build_prompt(&pr, Some("Keep it small."), 2, Some("Tests failed."));
        let second = build_prompt(&pr, Some("Keep it small."), 2, Some("Tests failed."));
        assert_eq!(first, second);
    }
}
