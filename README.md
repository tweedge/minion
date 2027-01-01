# minion-maintainer

minion-maintainer is a small, Linux-only daemon that watches open pull requests on GitHub repositories owned by configured accounts. It does deterministic work: it lists open pull requests from trusted authors, merges ones that are completely green and low-risk, and otherwise prepares a throwaway clone and runs a coding agent in a [microsandbox](https://github.com/superradcompany/microsandbox) microVM so the agent can fix the failing pull request in an environment matching the repository's toolchain. minion is the agent itself: it calls an OpenRouter-compatible model from the host and runs the model's `bash` tool calls inside the microVM, inspired by [FreeHand](https://github.com/microsoft/FreeHand). It confirms the agent actually produced a verified commit, restarts the agent when an attempt is not acceptable, and removes all temporary artifacts when the job is finished.

Only one agent job runs at a time, so each repository has at most one pull request in flight. The design and step-by-step plan live in [docs/DESIGN.md](docs/DESIGN.md) and [docs/PLAN.md](docs/PLAN.md).

## Requirements

- Linux on x86_64 or aarch64 with KVM: `/dev/kvm` must be available to the user running minion (for example, membership in the `kvm` group).
- The microsandbox host runtime, `msb` plus `libkrunfw`, installed in `~/.microsandbox` (the default) or pointed at by `MSB_HOME` / `MSB_PATH` / `MSB_LIBKRUNFW_PATH`. The microsandbox installer sets this up.
- An OCI image for `sandbox.image` that contains `bash`, `git`, and the project toolchain the agent needs. `buildpack-deps:bookworm-scm` is a small starting point; a project-specific image (`cargo`, Node, Python, ...) usually works better. The image is pulled on first use and cached by microsandbox.
- For the model: `agent.model` (required by config validation whenever the agent is enabled, in every run including `--dry-run`) and, for any run that is not `--dry-run`, the API key in the environment variable named by `agent.api_key_env` (when the agent is enabled).
- To build: a C compiler and `make` (for `ring` and, via `openrouter-rs`, `aws-lc-sys`).

## How a pass works

1. Resolve the repository set from `github.repositories` plus every non-archived repository owned by `github.owners` (forks only with `include_forks = true`), minus `exclude_repositories`. Explicit `repositories` entries are always kept, even if archived or a fork; `exclude_repositories` removes them too.
2. For each repository in order, list open pull requests, then for each pull request decide: merge, run the agent, skip, or wait. Decisions are deterministic and run one pull request at a time.
3. Merge only when `auto_merge.enabled` is true, the author is a merge author, the pull request is clean and mergeable, checks are green (`require_all_checks = true` means every check on the head commit passed and at least one check exists; with no checks at all the pull request is not auto-merged), and the changed file count is within `max_changed_files`. The merge request carries the expected head commit SHA, so GitHub refuses the merge if the branch moved.
4. For an agent job, clone the pull request head branch into a fresh directory under `<state_dir>/work/` and verify the cloned commit matches the head SHA from the API. The host agent runs in a fresh microVM built from `sandbox.image`: the workspace directory is bind-mounted at `/work` inside the VM, which is the working directory for every command of that attempt. The agent is told to make the smallest fix, commit on the current branch, and never push. An attempt only counts when the model replies without calling a tool, a new commit exists on top of the original head, and `verify_command` (when configured) exits zero in the same VM. The host then pushes the new head without force. A failed attempt is retried in a fresh VM with the previous failure fed back into the prompt, up to `max_attempts`; a rejected push ends the episode immediately as escalated.
5. Record the outcome in `state.json` and remove the throwaway workspace. An escalated pull request is not retried at the same head commit.
6. Print a one-line summary: `repos= prs= merged= agent_succeeded= escalated= skipped= errors=` (prefixed with `dry-run:` in dry-run mode).

An agent is only started when there is work to do: `trigger = "ci_failed"` runs it for failed checks, merge conflicts, or a branch that is behind, while `trigger = "all"` runs it for every eligible trusted pull request with no pending checks. Fork pull requests are skipped because their head branch is not writable from the repository.

A pass never lets one failure stop the rest: a repository that fails to list logs the error and counts toward `errors`, and a pass-level error (such as failing to resolve repositories) is logged to stderr. In `--once` mode a pass-level error exits 1; in the polling loop it is logged and the next pass runs after `poll_interval_secs`.

## Agent and microVM sandbox

The model API key and the GitHub token stay in minion on the host and are never passed into the microVM. Minion sends the task prompt (built from the pull request facts, failed checks, rules, instructions, and previous attempt feedback) to an OpenRouter-compatible chat completions model over `agent.api_url`, offering one tool, `bash`. Each `bash` tool call the model makes (`bash -lc <command>` at `/work` inside the microVM, clamped to `agent.bash_timeout_secs` or the call's `timeout_s`, truncated in the middle at 40,000 characters, and bounded by the attempt deadline) runs in that attempt's microVM, and its combined output and exit code or timeout status are appended to the conversation as the tool result. The conversation without the system message is also kept as a model-editable transcript at `.git/minion/transcript.json` (relative to the repository root; inside `.git` so the working tree stays clean, and the same relative path works inside the VM at `/work`). Minion writes the transcript as a JSON array of chat messages after every turn and mid-turn after each tool result, and before each model call it re-reads the file: if the model edited it (for example through `bash` to remove, shorten or reorganize old turns), the edited version is adopted and a `[harness] loaded your edited transcript.json (...)` note is appended; an edit that cannot be loaded keeps the previous transcript with a note explaining why. If the API rejects an edited transcript with a 400-class error (other than 408/429), minion restores the last accepted transcript with a `[harness]` note and retries that call once. After each tool turn minion appends a FreeHand-style `[harness]` status line: `turn N | context P tokens | total in I (cached C) out O tokens | $cost | E min elapsed`, with `cost unknown` when no usage cost was reported. The loop ends when the model replies without calling a tool; the attempt then proceeds to the same new-commit, verification, and push checks. The loop is capped at `agent.max_turns` turns per attempt, `agent.timeout_secs` seconds, and, when `agent.max_cost_usd` is set, the accumulated reported cost: once cost goes over budget, minion stops before running more tool calls or model requests and fails the attempt with `cost limit exceeded (...)`. Transient HTTP 408/429/5xx and connection failures are retried within that turn (up to 3 total request attempts with a short backoff) before failing the attempt. The agent needs `agent.model` and, for any run that is not `--dry-run`, the environment variable named by `agent.api_key_env` (default `OPENROUTER_API_KEY`), and it is built with the `openrouter-rs` crate (which also compiles `aws-lc-sys` alongside `ring`; keep a C compiler installed).

Each attempt boots its own microVM from `sandbox.image` through the `microsandbox` SDK (`local` and `net` features), named `minion-<pid>-<sequence>` and marked ephemeral so it is removed when it stops; `sandbox.cpus` and `sandbox.memory_mib` pass through to the SDK when set. The workspace directory is bind-mounted at `/work`, the VM runs as root, and git inside the VM is configured with `safe.directory = *` so it accepts the bind mount owned by the host user; repository identity (`user.name` / `user.email`) comes from the clone's `.git/config`. Machine changes the agent makes inside the VM (installed packages, files outside `/work`) last for that attempt only. The VM is stopped and removed on every outcome. The VM only sees what its image contains: no host environment variables, no GitHub token, and no model API key are forwarded. `verify_command` runs in the same VM as the attempt's bash calls (as an argv, without a shell).

There is no streaming yet, and the model can change its own context, so the conversation is not guaranteed to be sent in full on every turn.

## CLI usage

```
minion-maintainer [--config PATH] run [--once] [--dry-run]
minion-maintainer --help
minion-maintainer --version
```

`--once` runs a single pass and exits. Without it, the daemon runs a pass immediately and then sleeps `poll_interval_secs` between passes; Ctrl-C and SIGTERM (for example `systemctl stop`) break the loop cleanly and print `minion-maintainer: stopped`.

`--dry-run` lists what would happen without merging, running the agent, writing `state.json`, creating a workspace, or sweeping old workspaces. It still resolves repositories and lists pull requests through the GitHub API, and it opens the state directory like a normal start (the directory may be created if missing).

`--config PATH` may appear before or after `run`, and `--once` and `--dry-run` may appear in any order after `run`. The default config path is `$XDG_CONFIG_HOME/minion-maintainer/config.toml`, falling back to `$HOME/.config/minion-maintainer/config.toml`.

Exit codes:

- `0`: success, including a clean shutdown from the polling loop.
- `1`: a pass failed in `--once` mode (configuration and startup errors are `2`), or signal handling could not be set up.
- `2`: bad usage, a missing or invalid config file, a missing or empty token environment variable, or another startup error such as failing to open state.

Normal lines go to stdout; errors go to stderr and start with `minion-maintainer:`.

## Configuration

Start from [`config.example.toml`](config.example.toml), which documents every key with its default and loads as a valid configuration once you replace the placeholder owner. Unknown keys are rejected, including the removed `agent.mode`, `agent.command`, `agent.env`, and the `sandbox.backend`, `sandbox.runtime`, `sandbox.extra_args`, and `sandbox.command` keys. Relative paths (`state_dir`, `agent.instructions_file`) resolve relative to the config file's directory, and a leading `~/` expands with `$HOME`.

- Top level: `poll_interval_secs` (default 300) and optional `state_dir` (default `$XDG_STATE_HOME/minion-maintainer`, falling back to `$HOME/.local/state/minion-maintainer`).
- `[github]`: `token_env` (default `GITHUB_TOKEN`), `api_url` (default `https://api.github.com`), `git_base_url` (default `https://github.com`), `owners`, `repositories`, `exclude_repositories`, `include_forks` (default false), and `trusted_authors`. At least one of `owners` or `repositories` is required, and repository entries must be `owner/name`.
- `[auto_merge]`: `enabled` (default false), `authors` (empty means use `github.trusted_authors`), `require_all_checks` (default true; every check on the head commit must have passed and at least one must exist), `max_changed_files` (default 0, meaning no limit), and `merge_method` (`merge`, `squash`, or `rebase`; default `squash`).
- `[agent]`: `enabled` (default false), `trigger` (`ci_failed` or `all`; default `ci_failed`), `instructions` or `instructions_file` (not both), `max_attempts` (default 2), `timeout_secs` (default 1800), `verify_command` (argv run in the microVM after the agent finishes; empty skips verification), `model` (required and non-blank when `enabled` is true), `api_key_env` (default `OPENROUTER_API_KEY`), `api_url` (default `https://openrouter.ai/api/v1`), `max_turns` (default 60), `bash_timeout_secs` (default 120), and `max_cost_usd` (optional cost cap in US dollars per attempt, default unset/unlimited; when set it must be a finite number greater than 0).
- `[sandbox]`: `image` (required OCI image reference the microVM boots, e.g. `buildpack-deps:bookworm-scm` or your own toolchain image; it must contain `bash`, `git`, and the project toolchain), `cpus` (optional vCPU count, at least 1; unset uses the microsandbox default), and `memory_mib` (optional memory in MiB, at least 1; unset uses the microsandbox default).

The token is read from the environment variable named by `github.token_env`; missing or empty after trimming is a startup error naming the variable.

## State

The state directory holds `state.json` (written on the first recorded outcome) and a `work/` directory for throwaway clones (created as needed). `state.json` maps `owner/repo#number` to the last recorded status (`merged`, `agent_succeeded`, or `escalated`), the head commit it refers to, attempts used, the last error, and a timestamp. It is written atomically (temp file then rename). Each clone under `work/` is removed when its job finishes; any leftover entries are swept at the start of a non-dry-run pass. Escalated and merged records at the current head are skipped on later passes, and an `agent_succeeded` record below `max_attempts` continues the episode on the next pass. Use one process per state directory. MicroVMs are ephemeral (`minion-<pid>-<sequence>` names are replaced when reused) and stopped and removed when an attempt ends.

## Security notes

- Merge requests include the expected head commit SHA, so a branch that moved after it was inspected is not merged.
- The agent never pushes and history rewrites are rejected: a new commit must have the original head as an ancestor. Pushes are never forced (`git push` without `--force` or `--force-with-lease`).
- Branch protection is respected; there is no approval, review, or protection bypass.
- The GitHub token is passed to git through environment-derived config rather than command-line arguments (as an HTTP Basic auth header, `x-access-token:<token>`, which GitHub's git HTTPS endpoint requires; API calls use `Authorization: Bearer <token>`), is used for API calls and for host-side clone/push only, and is never passed into a microVM.
- The model API key is read from the environment at startup and used only in minion's own model client on the host. It is never placed in a prompt, log line, command argument, or microVM environment. Model progress logs go to stderr with the command preview only (never full tool output or keys).
- Every `bash` tool call and `verify_command` runs inside a microsandbox microVM built from `sandbox.image`, which has no host environment variables and no host filesystem access beyond the bind-mounted workspace at `/work`. Minion itself still runs as your user on the host (it clones, pushes, and manages workspaces), so treat the configured host as trusted.
- Transcript file I/O on the host refuses symlinks and other non-regular files in `.git/minion`, so the model inside the VM cannot turn the transcript into a way to read or overwrite host files outside the workspace.
- Only authors in `trusted_authors` are considered, and `auto_merge.authors` narrows merge eligibility further. Everyone else is skipped with no action.

## Building and testing

```
cargo build --release --locked
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check
cargo audit --deny warnings
```

Unit tests and the non-agent engine tests run without KVM. Tests marked `ignored` boot real microVM instances through microsandbox (they need KVM, the `msb` runtime and `libkrunfw`, and the `buildpack-deps:bookworm-scm` image in the local image cache). Run them on a host with KVM access:

```
sg kvm -c 'cargo test --locked --all-targets -- --ignored --test-threads=1'
```

The release binary is built for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (microsandbox's local runtime needs glibc).

## Not included yet

- GitLab, Gitea, or other non-GitHub forges.
- GitHub App authentication (a token in an environment variable is used instead).
- Approval reviews and branch-protection bypass.
- A daemon install script; `systemd/minion-maintainer.service` is an example user unit (SIGTERM is handled cleanly).
- Agent features beyond the loop: streaming responses, reasoning effort configuration, context compaction, images, MCP tools, and persistent VM sessions across attempts.
