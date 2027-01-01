# minion-maintainer

minion-maintainer is a small, Linux-only daemon that watches open pull requests on GitHub repositories owned by configured accounts. It does deterministic work: it lists open pull requests from trusted authors, merges ones that are completely green and low-risk, and otherwise prepares a throwaway clone and runs a coding agent inside a sandbox so the agent can fix the failing pull request in an environment matching the repository's toolchain. The agent is either an external CLI you supply (`agent.mode = "external"`, the default) or a built-in host agent (`agent.mode = "host"`) where minion calls the model itself and runs the model's `bash` tool calls in the sandbox, inspired by [FreeHand](https://github.com/microsoft/FreeHand). Either way it confirms the agent actually produced a verified commit, restarts the agent when an attempt is not acceptable, and removes all temporary artifacts when the job is finished.

Only one agent job runs at a time, so each repository has at most one pull request in flight. The design and step-by-step plan live in [docs/DESIGN.md](docs/DESIGN.md) and [docs/PLAN.md](docs/PLAN.md).

## How a pass works

1. Resolve the repository set from `github.repositories` plus every non-archived repository owned by `github.owners` (forks only with `include_forks = true`), minus `exclude_repositories`. Explicit `repositories` entries are always kept, even if archived or a fork; `exclude_repositories` removes them too.
2. For each repository in order, list open pull requests, then for each pull request decide: merge, run the agent, skip, or wait. Decisions are deterministic and run one pull request at a time.
3. Merge only when `auto_merge.enabled` is true, the author is a merge author, the pull request is clean and mergeable, checks are green (`require_all_checks = true` means every check on the head commit passed and at least one check exists; with no checks at all the pull request is not auto-merged), and the changed file count is within `max_changed_files`. The merge request carries the expected head commit SHA, so GitHub refuses the merge if the branch moved.
4. For an agent job, clone the pull request head branch into a fresh directory under `<state_dir>/work/` and verify the cloned commit matches the head SHA from the API. The agent runs inside the configured sandbox and is told to make the smallest fix, commit on the current branch, and never push. An attempt only counts when the agent finishes successfully (external mode: exits zero; host mode: the model replies without calling a tool), a new commit exists on top of the original head, and `verify_command` (when configured) exits zero. The host then pushes the new head without force. A failed attempt is retried with the previous failure fed back into the prompt, up to `max_attempts`; a rejected push ends the episode immediately as escalated.
5. Record the outcome in `state.json` and remove the throwaway workspace. An escalated pull request is not retried at the same head commit.
6. Print a one-line summary: `repos= prs= merged= agent_succeeded= escalated= skipped= errors=` (prefixed with `dry-run:` in dry-run mode).

An agent is only started when there is work to do: `trigger = "ci_failed"` runs it for failed checks, merge conflicts, or a branch that is behind, while `trigger = "all"` runs it for every eligible trusted pull request with no pending checks. Fork pull requests are skipped because their head branch is not writable from the repository.

A pass never lets one failure stop the rest: a repository that fails to list logs the error and counts toward `errors`, and a pass-level error (such as failing to resolve repositories) is logged to stderr. In `--once` mode a pass-level error exits 1; in the polling loop it is logged and the next pass runs after `poll_interval_secs`.

## Agent modes

`agent.mode` selects how a coding agent is run:

- `external` (default): minion runs `agent.command` (for example `opencode run`) inside the sandbox with the task prompt, either by replacing a `{prompt}` argv token or on the command's stdin. You install and configure the agent CLI yourself.
- `host`: minion is the agent. The model API key stays in minion on the host and is never passed into the sandbox. Minion sends the task prompt (built from the pull request facts, failed checks, rules, instructions, and previous attempt feedback) to an OpenRouter-compatible chat completions model over `agent.api_url`, offering one tool, `bash`. Each `bash` tool call the model makes (`bash -lc <command>` in the repository root, clamped to `agent.bash_timeout_secs` or the call's `timeout_s`, truncated in the middle at 40,000 characters, and bounded by the attempt deadline) is executed through the configured sandbox backend, and its combined output and exit code or timeout status are appended to the conversation as the tool result. A host-mode attempt uses one sandbox session for all of its tool calls and for `verify_command`, so on the `container` backend every command of one attempt runs in the same container (installed packages, caches, build outputs outside `/work`, and background jobs persist across calls); see the sandbox backends section for the container lifecycle. The conversation without the system message is also kept as a model-editable transcript at `.git/minion/transcript.json` (relative to the repository root; inside `.git` so the working tree stays clean and the same relative path works in the container sandbox at `/work`). Minion writes the transcript as a JSON array of chat messages after every turn and mid-turn after each tool result, and before each model call it re-reads the file: if the model edited it (for example through `bash` to remove, shorten or reorganize old turns), the edited version is adopted and a `[harness] loaded your edited transcript.json (...)` note is appended; an edit that cannot be loaded keeps the previous transcript with a note explaining why. If the API rejects an edited transcript with a 400-class error (other than 408/429), minion restores the last accepted transcript with a `[harness]` note and retries that call once. After each tool turn minion appends a FreeHand-style `[harness]` status line: `turn N | context P tokens | total in I (cached C) out O tokens | $cost | E min elapsed`, with `cost unknown` when no usage cost was reported. The loop ends when the model replies without calling a tool; the attempt then proceeds to the same new-commit, verification, and push checks as external mode. The loop is capped at `agent.max_turns` turns per attempt, `agent.timeout_secs` seconds, and, when `agent.max_cost_usd` is set, the accumulated reported cost: once cost goes over budget, minion stops before running more tool calls or model requests and fails the attempt with `cost limit exceeded (...)`. Transient HTTP 408/429/5xx and connection failures are retried within that turn (up to 3 total request attempts with a short backoff) before failing the attempt. The host agent needs `agent.model` and, for any run that is not `--dry-run`, the environment variable named by `agent.api_key_env` (default `OPENROUTER_API_KEY`), and it is built with the `openrouter-rs` crate (which also compiles `aws-lc-sys` alongside `ring`; keep a C compiler installed). The model API key is read at startup, kept in memory, and excluded from the container sandbox environment even if `agent.api_key_env` is listed in `agent.env` (the `host` and `custom` backends inherit the host environment, so only the container backend isolates it). `agent.command` is unused in host mode; `agent.env` has no effect on the host agent itself (it only controls which variables the container sandbox may receive).

Host mode runs the model's commands in whatever `sandbox.backend` you configure, so the container backend is the safe choice for untrusted output; the `host` backend gives the model the same access your user has. There is no streaming yet, and the model can change its own context, so the conversation is not guaranteed to be sent in full on every turn.

## Sandbox backends

The `sandbox.backend` setting controls where the agent and verification commands run. In every backend the host still does the clone and the push, and the GitHub token is never passed into the sandbox.

- `host`: runs commands directly on the host in the workspace directory, inheriting the host environment. Only use this with a trusted agent, since it can do anything your user can do.
- `container`: runs commands through `podman` or `docker`. The image must contain `git`, the agent CLI and project toolchain you need, and in host mode `bash` (used by the tool) and `/bin/sh` (the session container's hold loop). The workspace is bind-mounted at `/work` and the command runs there as your uid:gid with `HOME=/tmp`. Only environment variable names listed in `agent.env` are forwarded, and only names that exist on the host; the GitHub token is never forwarded even if its name is listed there. The container runtime is `sandbox.runtime` when set, otherwise the first of `podman` and `docker` that answers `--version`. `sandbox.extra_args` is inserted before the image in `runtime run` (for example `["--network", "none"]`).

  External mode keeps its one-shot behaviour: each command (the agent CLI, and `verify_command` when configured) gets a fresh `runtime run --rm` container. In host mode, one attempt (all of the model's `bash` tool calls plus `verify_command`) shares one container: it starts lazily on the first command (`runtime run --rm -d --name <name> --label minion-maintainer=1 ... <image> sh -c 'while :; do sleep 3600; done'`, with its own 300s timeout so the image can be pulled), each command runs with `runtime exec -w /work <name> bash -lc <command>`, and the container is removed with `runtime rm -f <name>` when the attempt finishes (success, failure, or timeout). Installed packages, tool caches, build outputs outside `/work`, and background jobs persist across the attempt's commands. If a command times out, its client is killed, the container is force-removed so the in-container process does not survive, and the next command starts a fresh container. Container names are `minion-<sanitized workspace dir>-<pid>-<seq>` (at most 63 characters) and are never reused; containers are never shared between attempts or workspaces. If the daemon crashes or is killed mid-attempt, a labelled container may be left behind: list them with `podman ps -a --filter label=minion-maintainer=1` (or `docker ps -a --filter label=minion-maintainer=1`), and remove them with `podman rm -f <name>` (or `docker rm -f <name>`).
- `custom`: prepends `sandbox.command` to every command run in the sandbox, replacing every `{workdir}` occurrence with the workspace path, then runs the resulting command with the host environment. This is the escape hatch for a microVM or VM wrapper such as `lima`, `colima`, `apple container`, `qemu`, or similar, so agents can run in native or VM-like environments while the daemon itself stays Linux-only.

The user must install `git`, the container runtime, a sandbox image with the agent and toolchain, and the agent CLI itself. The agent CLI must commit its work and exit non-zero on failure. `opencode run` can exit 0 even after denying permission prompts, so `verify_command` is the reliable oracle: set it to the command that actually proves the fix (for example `["cargo", "test", "--locked"]`). An attempt without a new commit is never accepted.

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

Start from [`config.example.toml`](config.example.toml), which documents every key with its default and loads as a valid configuration once you replace the placeholder owner. Unknown keys are rejected. Relative paths (`state_dir`, `agent.instructions_file`) resolve relative to the config file's directory, and a leading `~/` expands with `$HOME`.

- Top level: `poll_interval_secs` (default 300) and optional `state_dir` (default `$XDG_STATE_HOME/minion-maintainer`, falling back to `$HOME/.local/state/minion-maintainer`).
- `[github]`: `token_env` (default `GITHUB_TOKEN`), `api_url` (default `https://api.github.com`), `git_base_url` (default `https://github.com`), `owners`, `repositories`, `exclude_repositories`, `include_forks` (default false), and `trusted_authors`. At least one of `owners` or `repositories` is required, and repository entries must be `owner/name`.
- `[auto_merge]`: `enabled` (default false), `authors` (empty means use `github.trusted_authors`), `require_all_checks` (default true; every check on the head commit must have passed and at least one must exist), `max_changed_files` (default 0, meaning no limit), and `merge_method` (`merge`, `squash`, or `rebase`; default `squash`).
- `[agent]`: `enabled` (default false), `mode` (`external` or `host`; default `external`), `trigger` (`ci_failed` or `all`; default `ci_failed`), `command` (default `["opencode", "run", "--auto", "{prompt}"]`; external mode only), `env` (host variable names forwarded into the container sandbox; only affects the container backend, so it does nothing for the host agent's commands in the host/custom backends), `instructions` or `instructions_file` (not both), `max_attempts` (default 2), `timeout_secs` (default 1800), and `verify_command` (argv run after the agent exits; empty skips verification). When `command` contains no token equal to `{prompt}`, the prompt is sent on stdin. Commands run with the throwaway workspace as their working directory (in the container backend, the workspace is mounted at `/work`). Host mode adds `model` (required when enabled in host mode), `api_key_env` (default `OPENROUTER_API_KEY`), `api_url` (default `https://openrouter.ai/api/v1`), `max_turns` (default 60), `bash_timeout_secs` (default 120), and `max_cost_usd` (optional cost cap in US dollars per attempt, default unset/unlimited; when set it must be a finite number greater than 0).
- `[sandbox]`: `backend` (`host`, `container`, or `custom`; default `host`), `image` (required for `container`), `runtime` (`docker` or `podman`), `extra_args`, and `command` (required for `custom`).

The token is read from the environment variable named by `github.token_env`; missing or empty after trimming is a startup error naming the variable.

## State

The state directory holds `state.json` (written on the first recorded outcome) and a `work/` directory for throwaway clones (created as needed). `state.json` maps `owner/repo#number` to the last recorded status (`merged`, `agent_succeeded`, or `escalated`), the head commit it refers to, attempts used, the last error, and a timestamp. It is written atomically (temp file then rename). Each clone under `work/` is removed when its job finishes; any leftover entries are swept at the start of a non-dry-run pass. Escalated and merged records at the current head are skipped on later passes, and an `agent_succeeded` record below `max_attempts` continues the episode on the next pass. Use one process per state directory.

## Security notes

- Merge requests include the expected head commit SHA, so a branch that moved after it was inspected is not merged.
- The agent never pushes and history rewrites are rejected: a new commit must have the original head as an ancestor. Pushes are never forced (`git push` without `--force` or `--force-with-lease`).
- Branch protection is respected; there is no approval, review, or protection bypass.
- The GitHub token is passed to git through environment-derived config rather than command-line arguments, is never passed into the container sandbox, and is not forwarded through `agent.env` even if its name is listed. It is used for API calls and for host-side clone/push only. The `host` and `custom` sandboxes inherit the host environment, so they are only for trusted agents or wrappers that isolate the environment themselves.
- In host mode the model API key is read from the environment at startup and used only in minion's own model client on the host. It is never placed in a prompt, log line, command argument, or container sandbox environment, and the variable name is excluded from the container sandbox allowlist (the `host` and `custom` backends inherit the host environment, so they still see the host's variables; the model's bash commands run in whichever sandbox backend you configure). Model progress logs go to stderr with the command preview only (never full tool output or keys).
- Only authors in `trusted_authors` are considered, and `auto_merge.authors` narrows merge eligibility further. Everyone else is skipped with no action.
- The `host` sandbox runs the agent with your full user privileges and environment; use `container` or `custom` for untrusted agents.

## Building and testing

```
cargo build --release --locked
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check
```

Building requires a C compiler and `make` (for `ring` and, via `openrouter-rs`, `aws-lc-sys`).

## Not included yet

- GitLab, Gitea, or other non-GitHub forges.
- GitHub App authentication (a token in an environment variable is used instead).
- Approval reviews and branch-protection bypass.
- A daemon install script; `systemd/minion-maintainer.service` is an example user unit (SIGTERM is handled cleanly).
- Host-agent features beyond the loop: streaming responses, reasoning effort configuration, context compaction, images, and MCP tools.
