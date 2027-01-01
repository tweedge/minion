# minion-maintainer design

minion-maintainer is a small, Linux-only helper that watches open pull requests on GitHub repositories owned by configured accounts. It does deterministic work: it lists open pull requests from trusted authors, optionally merges ones that are completely green and low-risk, and otherwise prepares a throwaway clone and runs a coding agent inside a sandbox so the agent can fix the failing pull request in an environment matching the repository's toolchain. The agent is either a user-supplied CLI (`agent.mode = "external"`, the default) or minion's built-in host agent (`agent.mode = "host"`), where minion talks to an OpenRouter-compatible model API itself (the API key stays on the host and never enters the sandbox) and executes the model's `bash` tool calls in the sandbox; the loop is modelled on [FreeHand](https://github.com/microsoft/FreeHand). It confirms the agent actually produced a verified commit, restarts the agent when an attempt is not acceptable, and removes all temporary artifacts when the job is finished.

Only one agent job runs at a time, so each repository has at most one pull request in flight.

## Package

- Package and binary name: `minion-maintainer`, version `0.1.0`, edition 2024, `rust-version = "1.93"` (required by `openrouter-rs 0.31.0`).
- `[lints.rust] unsafe_code = "forbid"`.
- Dependencies, and nothing else: `anyhow = "1"`, `openrouter-rs = "0.31"`, `reqwest = { version = "0.13", default-features = false, features = ["json", "rustls-no-provider"] }`, `rustix = { version = "1", features = ["fs"] }`, `rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `tokio = { version = "1", features = ["fs", "io-util", "macros", "net", "process", "rt-multi-thread", "signal", "time"] }`, `toml = "1"`. `rustix` (safe wrappers, Apache-2.0/MIT, already in the lockfile through `tempfile`) provides the `openat`/`mkdirat`/`renameat`/`unlinkat`/`fstat` calls the host agent's transcript I/O needs; `unsafe` stays forbidden.
- TLS: before any HTTP client is built, install the ring crypto provider once with `#[allow(deprecated)] rustls::crypto::ring::default_provider().install_default()`. `reqwest` needs a process-wide provider because of the `rustls-no-provider` feature. `openrouter-rs` enables reqwest's `rustls` feature (aws-lc-rs), so the build also compiles `aws-lc-sys` alongside `ring` (both use cc-rs by default; no cmake needed); both providers end up in the binary, and ring is the installed default.
- `openrouter-rs 0.31.0` requires Rust 1.93, so the manifest's `rust-version` is `"1.93"`; the pinned toolchain is stable (`rust-toolchain.toml`, currently 1.99).
- Code style: plain functions and data, no traits unless a real cut point emerges, no `unsafe`. Formatting must pass `cargo fmt --all --check`, lints `cargo clippy --all-targets -- -D warnings`, tests `cargo test --all-targets`.

## CLI

```
minion-maintainer [--config PATH] run [--once] [--dry-run]
minion-maintainer --help
minion-maintainer --version
```

- Default config path: `$XDG_CONFIG_HOME/minion-maintainer/config.toml`, falling back to `$HOME/.config/minion-maintainer/config.toml`.
- `--once` runs a single pass and exits. Without it, run a pass immediately and then every `poll_interval_secs`, sleeping in a `tokio::select!` with `ctrl_c` so the process exits cleanly on SIGINT/SIGTERM. Errors in a pass are logged and do not end the loop.
- `--dry-run` lists what would happen and performs no mutations: no merge API calls, no agent runs, no state writes, no workspace creation or sweeping.
- Exit codes: 0 success, 2 bad usage or bad config. Missing token is a startup error (exit 2 with a clear message naming the environment variable).
- Logging is plain lines on stdout for actions and stderr for errors. No logging framework.

## Configuration

Paths inside the config (`state_dir`, `instructions_file`) resolve relative to the config file's directory when not absolute; a leading `~/` is expanded with `$HOME`. `state_dir` defaults to `$XDG_STATE_HOME/minion-maintainer`, falling back to `$HOME/.local/state/minion-maintainer`.

```toml
poll_interval_secs = 300
# state_dir = "state"            # optional

[github]
token_env = "GITHUB_TOKEN"        # name of the environment variable holding the token
api_url = "https://api.github.com"
git_base_url = "https://github.com"
owners = ["tweedge"]              # every non-fork, non-archived repository owned by these users/orgs
repositories = ["tweedge/goodbar"] # explicit "owner/name" entries, added to the resolved set
exclude_repositories = []         # exact "owner/name" entries removed from the resolved set
include_forks = false             # when true, fork repositories are kept for owners
trusted_authors = ["dependabot[bot]", "renovate[bot]", "tweedge"]

[auto_merge]
enabled = false
authors = []                      # empty means use github.trusted_authors
require_all_checks = true         # true: every check run on the head commit must have passed and at least one must exist
max_changed_files = 0             # 0 means no limit
merge_method = "squash"           # merge | squash | rebase

[agent]
enabled = false
mode = "external"                 # external | host
trigger = "ci_failed"             # ci_failed | all
command = ["opencode", "run", "--auto", "{prompt}"] # external mode only
env = ["ANTHROPIC_API_KEY"]       # host variables forwarded into the container sandbox (only affects the container backend)
# instructions = "..."            # inline extra instructions for the agent
# instructions_file = "agent.md"  # file with extra instructions; not together with instructions
max_attempts = 2
timeout_secs = 1800
verify_command = []               # argv run in the sandbox after the agent exits; empty skips it
# model = "anthropic/claude-sonnet-4" # required when enabled in host mode
# api_key_env = "OPENROUTER_API_KEY"  # host env var holding the model API key
# api_url = "https://openrouter.ai/api/v1"
# max_turns = 60
# bash_timeout_secs = 120
# max_cost_usd = 5.0

[sandbox]
backend = "host"                  # host | container | custom
# image = "ubuntu:24.04"          # required for container
# runtime = "podman"              # docker | podman; unset tries podman then docker
# extra_args = []                 # extra arguments inserted before the image in `runtime run`
# command = []                    # required for custom: wrapper argv prepended to every command
```

Defaults: `poll_interval_secs = 300`, `token_env = "GITHUB_TOKEN"`, `api_url = "https://api.github.com"`, `git_base_url = "https://github.com"`, `auto_merge.enabled = false`, `auto_merge.require_all_checks = true`, `auto_merge.max_changed_files = 0`, `auto_merge.merge_method = "squash"`, `agent.enabled = false`, `agent.mode = "external"`, `agent.trigger = "ci_failed"`, `agent.command = ["opencode", "run", "--auto", "{prompt}"]`, `agent.max_attempts = 2`, `agent.timeout_secs = 1800`, `agent.model = None`, `agent.api_key_env = "OPENROUTER_API_KEY"`, `agent.api_url = "https://openrouter.ai/api/v1"`, `agent.max_turns = 60`, `agent.bash_timeout_secs = 120`, `agent.max_cost_usd = None` (unlimited), `sandbox.backend = "host"`.

Validation errors: at least one of `owners` or `repositories`; repository entries are `owner/name`; `auto_merge.merge_method` is one of merge/squash/rebase; `agent.command` non-empty when agent is enabled in external mode; `agent.model` non-blank when agent is enabled in host mode (in host mode `command` is not required, and `env` is still accepted though unused); `agent.api_key_env` and `agent.api_url` non-blank; `instructions` and `instructions_file` not both set; `instructions_file` must exist when set; `max_attempts >= 1`; `timeout_secs >= 1`; `max_turns >= 1`; `bash_timeout_secs >= 1`; `max_cost_usd` finite and greater than 0 when set; `poll_interval_secs >= 1`; container backend requires `image`; custom backend requires non-empty `command`; unknown fields are rejected.

`Config::load(path: &Path) -> anyhow::Result<Config>` reads and validates. `Config` keeps the directory of the config file in a non-serde field `config_dir: PathBuf` so resolved paths are available, and provides `resolved_state_dir(&self) -> PathBuf`.

## GitHub client (`github.rs`)

The token comes from `std::env::var(&cfg.github.token_env)` in `main`; empty or missing is a startup error. `Github::new(api_url: &str, token: String) -> anyhow::Result<Github>` builds a `reqwest::Client` and trims a trailing slash from `api_url`.

Data model (all `Clone, Debug`):

```rust
pub struct PullRequest {
    pub repo: String,                 // "owner/name"
    pub number: u64,
    pub title: String,
    pub url: String,
    pub author_login: String,         // GraphQL login, e.g. "dependabot" for bot accounts
    pub author_is_bot: bool,          // __typename == "Bot"
    pub is_draft: bool,
    pub head_ref: String,
    pub head_oid: String,
    pub base_ref: String,
    pub is_cross_repository: bool,    // fork PR: we cannot push to its head branch
    pub mergeable: Option<String>,    // MERGEABLE | CONFLICTING | UNKNOWN
    pub merge_state_status: Option<String>, // CLEAN | DIRTY | BLOCKED | BEHIND | UNSTABLE | HAS_HOOKS | DRAFT | UNKNOWN
    pub changed_files: u32,
    pub checks: Vec<CheckContext>,    // empty when statusCheckRollup is null
    pub rollup_state: Option<String>, // statusCheckRollup.state when present
}

pub enum CheckContext {
    CheckRun { name: String, status: Option<String>, conclusion: Option<String>, details_url: Option<String> },
    Status { context: String, state: String, target_url: Option<String> },
}

pub struct RepoInfo { pub full_name: String, pub fork: bool, pub archived: bool }
pub struct MergeOutcome { pub merged: bool, pub message: String }
```

- `list_open_prs(&self, repo: &str) -> anyhow::Result<Vec<PullRequest>>`: one GraphQL `POST {api_url}/graphql` query, paginated with `after` until `hasNextPage` is false (page size 50). Fill `repo` from the argument. A GraphQL `errors` array is an error even with HTTP 200. The query asks for: `number title url isDraft headRefName headRefOid baseRefName isCrossRepository mergeable mergeStateStatus changedFiles author { login __typename } statusCheckRollup { state contexts(first: 100) { nodes { __typename ... on CheckRun { name status conclusion detailsUrl } ... on StatusContext { context state targetUrl } } } }`. Unknown node types are skipped. `statusCheckRollup` and `author` can be null.
- `list_owner_repositories(&self, owner: &str) -> anyhow::Result<Vec<RepoInfo>>`: `GET {api_url}/users/{owner}` to read `type`; for `"Organization"` list `GET {api_url}/orgs/{owner}/repos?per_page=100&type=all&page=N`, otherwise `GET {api_url}/users/{owner}/repos?per_page=100&type=owner&page=N`; follow pages until a page returns fewer than 100 entries. Map `full_name`, `fork`, `archived`.
- `resolve_repositories(&self, cfg: &GithubConfig) -> anyhow::Result<Vec<String>>`: explicit `repositories` plus each owner's repositories (skipping `archived`, and skipping `fork` unless `include_forks`), minus `exclude_repositories` (case-insensitive), deduplicated and sorted. Errors listing one owner abort resolution with context naming the owner.
- `merge_pull_request(&self, repo: &str, number: u64, sha: &str, method: &str) -> anyhow::Result<MergeOutcome>`: `PUT {api_url}/repos/{repo}/pulls/{number}/merge` with JSON `{ "sha": sha, "merge_method": method }`. 200 with `merged: true` is success; any other status or `merged: false` returns `Ok(MergeOutcome { merged: false, message })` using GitHub's `message` field when present; network and decoding failures are `Err`.
- Headers on every request: `Authorization: Bearer <token>` (when non-empty), `User-Agent: minion-maintainer`, `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`. GraphQL uses `Content-Type: application/json`.
- Tests: serve canned JSON from a tiny local `tokio::net::TcpListener` HTTP mock (read headers, read `Content-Length` body, write a `Connection: close` response). Cover: PR parsing including bot author, null rollup, CheckRun + StatusContext nodes, pagination, GraphQL error, merge success and refusal, owner repo resolution with forks/archived/exclude.

## Policy (`policy.rs`)

Pure functions over `PullRequest` and `Config`.

- `is_author_allowed(login: &str, allow: &[String]) -> bool`: case-insensitive; both sides normalized by trimming and stripping a trailing `[bot]`. So configured `dependabot[bot]` matches GraphQL's `dependabot` and REST's `dependabot[bot]`.
- `pub struct CheckTally { pub passed: Vec<String>, pub failed: Vec<String>, pub pending: Vec<String> }` with `tally_checks(pr: &PullRequest) -> CheckTally`. Names: CheckRun `name`; Status `context`. CheckRun passes when `status == Some("COMPLETED")` and `conclusion` is `SUCCESS`, `NEUTRAL`, or `SKIPPED`; fails on `FAILURE`, `TIMED_OUT`, `CANCELLED`, `ACTION_REQUIRED`, `STARTUP_FAILURE`, `STALE`, or a completed run with a missing conclusion; otherwise pending. Status passes on `SUCCESS`, fails on `FAILURE` or `ERROR`, otherwise pending.
- `pub enum Decision { Merge, Agent, Skip(String), Wait(String) }` with `decide(pr: &PullRequest, cfg: &Config) -> Decision`.
- Decision rules in order:
  1. Draft → `Skip("draft")`.
  2. Author not in `cfg.github.trusted_authors` → `Skip("untrusted author")`.
  3. Let `merge_authors = auto_merge.authors` if non-empty else `trusted_authors`. `merge_candidate = auto_merge.enabled && is_author_allowed(author, merge_authors)`.
  4. If `merge_candidate`: merge when `merge_state_status == Some("CLEAN")` and (`require_all_checks` is false, or `tally.passed` is non-empty and `tally.failed` and `tally.pending` are empty) and (`max_changed_files == 0` or `changed_files <= max_changed_files`). If the PR is mergeable and checks are green but `merge_state_status` is `UNKNOWN` or `None`, return `Wait("mergeability unknown")`.
  5. Agent path. If `!agent.enabled` → `Skip(reason describing merged-not-eligible or nothing to do)`. If `is_cross_repository` → `Skip("fork pull request")`. If `tally.pending` is non-empty → `Wait("checks pending")` (in both triggers).
  6. `needs_work = !tally.failed.is_empty() || mergeable == Some("CONFLICTING") || merge_state_status in {Some("DIRTY"), Some("BEHIND")}`.
  7. `trigger == All` → `Agent`; `trigger == CiFailed`: `needs_work` → `Agent`, else `Skip("nothing to do")`.

## State (`state.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrStatus { Merged, AgentSucceeded, Escalated }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrRecord {
    pub status: PrStatus,
    pub head_oid: String,       // the PR head this record is about; after a successful push, the pushed commit
    pub attempts: u32,          // agent attempts used in this episode
    pub last_error: Option<String>,
    pub updated_at: u64,        // unix seconds
}

pub struct StateStore { /* state_dir, state */ }
```

- `StateStore::open(state_dir: &Path) -> anyhow::Result<StateStore>` creates the directory, loads `state.json` when present (format `{ "prs": { "owner/repo#123": PrRecord } }`), default empty otherwise.
- `get(&self, key: &str) -> Option<&PrRecord>`, `set(&mut self, key: &str, record: PrRecord) -> anyhow::Result<()>` (updates memory and atomically saves: write `state.json.tmp`, rename over `state.json`), `state_dir(&self) -> &Path`, `work_dir(&self) -> PathBuf` (`state_dir/work`).
- `sweep_work_dir(work_root: &Path) -> anyhow::Result<usize>` removes every entry inside `work_root` and returns the count; missing directory is zero. The caller only calls it when no job is running.

## Workspace (`workspace.rs`)

```rust
pub struct Workspace { /* path, original_head, branch, git_base_url */ }
pub struct CloneOptions<'a> {
    pub work_root: &'a Path,
    pub key: &'a str,             // "owner/repo#123", sanitized into the directory name
    pub git_base_url: &'a str,
    pub repo: &'a str,
    pub head_ref: &'a str,
    pub head_oid: &'a str,
    pub token: &'a str,
}
```

- `clone_pr(opts: &CloneOptions<'_>) -> anyhow::Result<Workspace>`: create a unique directory under `work_root` (sanitize key to `[A-Za-z0-9._-]`, add unix seconds and pid), clone with git: `git clone --depth 50 --branch <head_ref> --single-branch <url> <dir>` where `<url>` is `{git_base_url trimmed of trailing /}/{repo}.git`. When `git_base_url` starts with `https://` and token is non-empty, authenticate with `GIT_CONFIG_COUNT=1`, `GIT_CONFIG_KEY_0=http.extraheader`, `GIT_CONFIG_VALUE_0=Authorization: Bearer <token>` in the git process environment (never put the token in argv). Local `file://` test remotes get no auth config. After cloning: verify `git rev-parse HEAD` equals `head_oid` (otherwise remove the clone and error "remote head changed"), set local `user.name = "minion-maintainer"` and `user.email = "minion-maintainer@users.noreply.github.com"`.
- Methods: `path(&self) -> &Path`, `original_head(&self) -> &str`, `branch(&self) -> &str`; `async fn new_head(&self) -> anyhow::Result<Option<String>>`: `Ok(None)` when HEAD equals the original head; `Ok(Some(sha))` when HEAD differs and the original head is an ancestor of HEAD (check `git merge-base --is-ancestor <original> HEAD`); error when HEAD differs and the original is not an ancestor (rewritten history is not acceptable). `async fn push(&self, token: &str) -> anyhow::Result<()>`: push the current HEAD with `git push --no-verify origin HEAD:refs/heads/<branch>` (same auth env for https), never force.
- `cleanup(workspace: Workspace)` removes the directory and ignores "not found". Also `remove_workspace_dir(path: &Path)` for a failed clone.
- Implementation shells out to `git` via `tokio::process::Command`; failures include stderr in the error message. Tests create local bare repositories under a temp dir and use `file://` URLs.

## Sandbox (`sandbox.rs`)

```rust
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

pub struct Sandbox { /* config clone, forwarded env names */ }
```

- `Sandbox::new(cfg: &SandboxConfig, env_allowlist: &[String]) -> anyhow::Result<Sandbox>` validates and stores configuration.
- `async fn run(&self, workdir: &Path, argv: &[String], stdin: Option<&str>, timeout: Duration) -> anyhow::Result<CommandOutput>`. Non-empty `argv` required. Run the child, write `stdin` then close it, capture stdout and stderr, enforce the timeout (kill the child on timeout and return `timed_out: true, success: false`). `success` is `status.success() && !timed_out`.
- Backends:
  - `host`: execute `argv` directly with `current_dir(workdir)` and inherit the host environment.
  - `container`: runtime is `runtime` if configured, else run `podman --version`, then `docker --version`, and use the first that succeeds (error naming both if neither). Build: `<runtime> run --rm [-i when stdin is Some] --user <uid>:<gid> -v <workdir>:/work -w /work -e HOME=/tmp <extra_args...> -e <NAME> (for each allowlisted env var present on the host, passing the name only so its value is not on argv) <image> <argv...>`. uid/gid come from `id -u` and `id -g`. The GitHub token is never in the allowlist.
  - `custom`: argv is `[each token of sandbox.command with every "{workdir}" occurrence replaced by the workspace path] + argv`; run with `current_dir(workdir)`, inherit the host environment.
- `Sandbox::session(&self, workdir: &Path) -> anyhow::Result<SandboxSession>` creates a session; `SandboxSession` owns its state and exposes `run(&mut self, argv: &[String], stdin: Option<&str>, timeout: Duration) -> anyhow::Result<CommandOutput>` and `finish(&mut self)` (both async). Host and custom sessions delegate every `run` to the same one-shot execution as `Sandbox::run`, and `finish` is a no-op (those backends already share the host environment). A container session starts one detached container lazily on its first `run` (session creation runs nothing) and reuses it for every later command, so tool state persists across commands:
  - Start argv: `<runtime> run --rm -d --name <name> --label minion-maintainer=1 --user <uid>:<gid> -v <workdir>:/work -w /work -e HOME=/tmp <extra_args...> -e <NAME>... <image> sh -c 'while :; do sleep 3600; done'`, run with the workdir as its current dir and a fixed 300s start timeout (`CONTAINER_START_TIMEOUT`; the first start may pull the image). A non-zero exit or timeout is an `Err` naming the container and including stderr (never stdout, which holds the container id); a spawn failure is an `Err` like today. The hold loop keeps the container alive until it is removed or its main process ends (`--rm`).
  - Exec argv: `<runtime> exec [-i when stdin is Some] -w /work <name> <argv...>` (user, HOME, env, and mount were set at start and are inherited), run with the caller's timeout. On timeout the CLI client is killed by `execute`, then the container is force-removed (`<runtime> rm -f <name>`, errors ignored, 30s `CONTAINER_REMOVE_TIMEOUT`), the state is cleared so the next `run` starts a fresh container, and the timed-out `CommandOutput` is returned like `Sandbox::run`. Removing the container stops any in-container command that outlived the killed client.
  - `finish` force-removes the container if one exists (`<runtime> rm -f <name>`, errors ignored, bounded 30s timeout), clears the state, and is idempotent. Cleanup on drop is not possible without async, so callers must call `finish()` on every path.
  - Container names: `minion-<sanitized>-<pid>-<seq>` from `container_name(workdir, pid, seq)`: the workspace directory's file name has ASCII letters lowercased, every other character replaced with `-`, leading/trailing `-` trimmed, empty → `workspace`; the sanitized part is capped so the name is at most 63 characters (trailing `-` trimmed again after the cut), and `seq` comes from a process-wide `AtomicU64`; names are never reused, so concurrent minion processes and sessions never collide. Each session owns its container; containers are never shared across attempts or workspaces.
  - Pure helpers `container_start_argv`, `container_exec_argv`, `container_remove_argv`, `container_name` (and `resolve_runtime`, `host_id`, `forwarded_env_names`) are unit-tested without a runtime; `container_argv` stays for one-shot `run` (external mode, verify in external mode).
- `prompt_argv(command: &[String], prompt: &str) -> (Vec<String>, Option<String>)`: if any token equals `{prompt}`, replace that token with the full prompt and return `(argv, None)`; otherwise return `(command unchanged, Some(prompt))` so the prompt is delivered on stdin.

## Agent loop (`agent.rs`)

```rust
pub enum AgentOutcome { Succeeded { new_head: String }, Failed { last_error: String } }
pub struct AgentResult { pub outcome: AgentOutcome, pub attempts_used: u32, pub attempts_this_run: u32 }
```

- `async fn run_attempts(workspace: &Workspace, pr: &PullRequest, cfg: &Config, sandbox: &Sandbox, token: &str, api_key: Option<&str>, prior_attempts: u32) -> AgentResult`.
- Loop `attempt` from `prior_attempts + 1` to `cfg.agent.max_attempts` inclusive. Each attempt: build the prompt with `prompt::build_prompt(pr, instructions, attempt, previous_feedback)`. In external mode turn `cfg.agent.command` into argv/stdin with `prompt_argv` and run it in the sandbox with `cfg.agent.timeout_secs`; external mode and its `verify_command` keep using one-shot `sandbox.run` (a fresh container per command on the container backend). In host mode require `api_key` (missing is the retryable feedback "host agent API key not configured"), then create one session for the attempt with `sandbox.session(workspace.path())` (creation errors become the retryable feedback "host agent failed to start sandbox session: ..."), pass `&mut session` to `host_agent::run_attempt(workspace.path(), cfg, session, api_key, &prompt, timeout)` (its errors become the retryable feedback "host agent failed: ..."), and run `verify_command` through the same session (`session.run(&verify_command, None, timeout)`) so verification sees tools installed during the attempt. `session.finish().await` runs once on every path (errors, timeouts, missing commit, verify result, success) before the host-side push; an inner helper returns the outcome so no early return skips `finish`. If acceptable, `workspace.push(token)`; a successful push returns `Succeeded { new_head }` with `attempts_used = attempt`. A failed push ends the loop immediately as `Failed` (do not retry a rejected push).
- Any other failure builds a short feedback string for the next attempt (what failed: exit code, timeout, no new commit, verify failure, plus a tail of the last ~2000 chars of stderr/stdout of the failing command), and continues. When attempts run out return `Failed { last_error }` with `attempts_used = cfg.agent.max_attempts` (or `prior_attempts` when the loop body never ran). `attempts_this_run` counts invocations in this call.
- Extra instructions: `cfg.agent.instructions`, else contents of `instructions_file`, else none.

## Host agent (`host_agent.rs`)

`host_agent::run_attempt(workdir: &Path, cfg: &Config, session: &mut SandboxSession, api_key: &str, task_prompt: &str, timeout: Duration) -> anyhow::Result<String>` runs one attempt of the built-in loop and returns the model's final reply text. It is used only when `agent.mode == AgentMode::Host`; the caller creates the session for the attempt and finishes it after.

- Client: `OpenRouterClient::builder().api_key(api_key).base_url(cfg.agent.api_url.trim_end_matches('/')).x_title("minion-maintainer").http_client(reqwest::Client with a 10s connect timeout).build()`. Requests go to `<api_url>/chat/completions` with `Authorization: Bearer <api_key>`. The ring rustls provider is installed first with the same helper pattern as `github.rs` (installing twice is a no-op).
- Conversation: the system message `Message::new(Role::System, SYSTEM_PROMPT)` is kept separate; the rest of the conversation is the transcript, a `Vec<Message>` starting with the task prompt (`prompt::build_prompt(...)`). Requests send the system message followed by the transcript items. `SYSTEM_PROMPT` is a concise runtime description (~230 words, modelled on FreeHand's `prompt.md`): a minimal loop, one `bash` tool, commands run as `bash -lc` in the repository root (the working directory; host paths are never named), output truncated in the middle at 40,000 characters, the model-editable context file at `.git/minion/transcript.json` (relative to the repository root; the framework writes it after every turn and an edited version is what gets sent next), a `[harness]` status line after each turn, make the smallest fix, commit on the current branch, leave the working tree clean, do not push, and reply without calling a tool to finish.
- Transcript file: always on in host mode. Stored at `<workdir>/.git/minion/transcript.json` (inside `.git` so `git status` stays clean; the sandbox container mounts the workspace at `/work`, so the same relative path works everywhere). On disk it is a pretty-printed JSON array of OpenRouter chat messages (the non-system items, `Vec<openrouter_rs::api::chat::Message>`), so the model can rewrite it through `bash`. It is written with an atomic temp-file-then-rename (`transcript.json.tmp`) at initialization before the first model call, after each assistant message, after each tool result, after each status note, and after adopting an edit; the `.git/minion` directory is created on first write. Because the sandboxed model controls `.git/minion` and may leave processes running, transcript I/O never re-resolves a path across a check and a use: it works relative to directory descriptors opened with `O_NOFOLLOW | O_DIRECTORY` (`openat` from the workspace, then `.git`, then `.git/minion`, created one component at a time with `mkdirat`), the transcript is opened with `O_NOFOLLOW | O_NONBLOCK` and classified with `fstat` on that descriptor (regular file only, at most 64 MiB, and reads are capped at the same limit), the temp file is created with `O_CREAT | O_EXCL | O_NOFOLLOW` after unlinking any leftover entry, and `renameat` replaces the transcript inside the opened directory (an empty directory planted at that path is removed and the rename retried). A symlink, FIFO, directory, unreadable or oversized file is reported to the model as `could not be loaded (<reason>); the previous transcript is used.` and the next save replaces it with a regular transcript file; an unreadable `.git/minion` directory fails the attempt when saving.
- Transcript edits: before each model call (and after each tool result, mid-turn), the file is re-read. If its bytes differ from what minion last wrote, it is parsed as `Vec<Message>` and must not contain a `system` message (the system prompt is fixed); a valid edit is adopted (the current turn's assistant messages and tool results are kept after the edited items unless the edit already contains them), a `[harness] loaded your edited transcript.json (<before> -> <after> items).` note is appended as a user message, and the file is rewritten; an edit that cannot be parsed keeps the previous transcript and appends `[harness] transcript.json was edited but could not be loaded (<err>); the previous transcript is used.`. The last accepted snapshot (the items of the last successful model request, refreshed at the end of each clean turn) is kept so a rejected edit can be restored with the current turn's items.
- Rejection revert: a model call that fails with an `OpenRouterError::Api` 4xx other than 408/429 while an adopted edit is pending is treated as the API rejecting the edited transcript. Minion restores the last accepted snapshot plus the current turn's items, appends `[harness] your edited transcript was rejected by the API (<reason>); the previous transcript was restored.` as a user message, writes the transcript, and retries the same turn once (a second rejection fails the attempt with the model request error). Other errors propagate unchanged; the restore-retry happens at most once per turn because the pending flag is cleared on restore.
- Tool: one function tool `bash` with schema `{type: object, properties: {command: {type: string}, timeout_s: {type: integer}}, required: ["command"], additionalProperties: false}`. Each turn builds `ChatCompletionRequest::builder().model(model).messages(messages.clone()).tools(vec![bash]).tool_choice_auto().parallel_tool_calls(false).build()` and sends it non-streaming with `client.chat().create(&request)`.
- Retries: a model request is wrapped in `tokio::time::timeout(remaining, ...)` against the attempt deadline `Instant::now() + timeout`. HTTP 408/429/5xx (`ApiErrorContext::is_retryable`) and `HttpRequestErrorKind::Timeout`/`Connect` are retried up to 3 total attempts with 1s then 2s backoff (a server `Retry-After` is honored up to 10s, and every sleep is clamped to the remaining time); anything else fails the attempt immediately with `model request failed: <err>`.
- Response handling: a successful response marks the transcript as accepted and accounts usage into per-attempt totals (last `prompt_tokens` as the context size; `input`/`cached`/`output` tokens accumulated; `cost` summed when present with `cost_known` tracking whether any response reported one). `choices.first()` must exist and have a non-streaming `message`; a choice `error` fails the attempt. `finish_reason` `length` fails with "model response was truncated (finish_reason=length)", `content_filter` and `error` fail with their own messages; other reasons are accepted. When the choice has no tool calls (including `stop`), the assistant message is appended via `Message::try_from(message)` and the trimmed content is returned (empty content is allowed; the engine's new-commit check decides); a final reply is never blocked by the cost cap. When there are tool calls, and `agent.max_cost_usd` is set and accumulated cost is over it, the attempt fails with `cost limit exceeded ($X > $Y)` before any tool runs or another model call is made. Otherwise the assistant message is appended via `Message::try_from` (preserving reasoning fields for tool-call continuity), each tool call runs in order, and its result is appended with `Message::tool_response_named(id, name, result)`; after each tool result the transcript is re-read for edits and written.
- Tool call execution: unknown tool names return "unknown tool <name>". `bash` arguments are parsed from `arguments_json()`: invalid JSON, non-object, missing/non-string `command`, or non-integer `timeout_s` return explanatory text (`bash: ...; nothing was run`) as the tool result instead of failing. `timeout_s` is optional (default `cfg.agent.bash_timeout_secs`), clamped to 1..=86400, then clamped to the remaining attempt time; no remaining time fails the attempt. The command runs as `session.run(["bash", "-lc", command], None, timeout)` in the attempt's sandbox session, so tool state (installed packages, tool caches, build outputs outside the bind mount, background jobs) persists across the attempt's `bash` calls on the container backend. Result text is `$ <command>\n<combined stdout then stderr>` (trailing newlines trimmed) truncated in the middle to `MAX_TOOL_OUTPUT_CHARS = 40_000` characters with the marker `\n…[N chars truncated]…\n`, followed by `[exit <code>, <secs>s]`, `[exit unknown, <secs>s]` when signalled, or `[killed after <timeout>s timeout]` when the sandbox timed out; a sandbox `Err` becomes `bash: <error>` as the tool result.
- After the tool results of a turn, a `[harness] turn N | context P tokens | total in I (cached C) out O tokens | $cost | E min elapsed` status line is appended as a user message, where `P` is the last response's `prompt_tokens`, `I`/`C`/`O` are accumulated across the attempt's responses, `cost` is `${cost:.2}` when any response reported one (otherwise `cost unknown`), and `E` is elapsed attempt time in minutes. Progress lines go to stderr: `host-agent: turn N: bash <preview>` (command whitespace flattened and truncated to 80 chars) and the exit/timeout tail, plus transcript load/rejection lines; full tool output and API keys are never logged.
- Loop budget: up to `cfg.agent.max_turns` model turns; exhausting it returns "model reached max_turns (N) without finishing". The attempt deadline applies before every model request and every tool call; expiry returns "host agent timed out after Ns". When `agent.max_cost_usd` is set, exceeding it after a response with tool calls fails the attempt with `cost limit exceeded ($X > $Y)` before running the tools. Every error is returned to `agent.rs` as retryable attempt feedback.
- No streaming, reasoning effort config, context compaction, or images in this phase. Host-mode attempts use one `SandboxSession` (one container per attempt on the container backend, removed when the attempt ends); containers are not kept alive across attempts, PRs, or daemon restarts.

## Prompt (`prompt.rs`)

`build_prompt(pr: &PullRequest, instructions: Option<&str>, attempt: u32, previous_feedback: Option<&str>) -> String` produces plain text with: a one-paragraph task statement ("You are in a throwaway clone of {repo}..."), PR facts (repo, number, url, title, author, head branch, base branch), what is failing (failed check names from `tally_checks`, or "merge conflicts"/"branch is behind" when no failed checks), built-in rules (work only inside the current directory; make the smallest change that makes the failing checks pass; do not revert, downgrade, or replace the dependency update the pull request is for; do not disable or delete tests; commit on the current branch; do not push; leave the working tree clean), the attempt number, user instructions when present, and previous attempt feedback when present. Tests check the dynamic parts and the feedback section.

## Engine (`engine.rs`)

```rust
pub struct Engine { /* cfg, gh, state, sandbox, token, model_api_key, dry_run */ }
pub struct RunSummary { pub repos: usize, pub prs: usize, pub merged: usize, pub agent_succeeded: usize, pub escalated: usize, pub skipped: usize, pub errors: usize }
```

- `Engine::new(cfg: Config, gh: Github, state: StateStore, sandbox: Sandbox, token: String, model_api_key: Option<String>, dry_run: bool) -> Engine`. `model_api_key` is the host agent's model API key when `agent.enabled && agent.mode == AgentMode::Host`, otherwise `None`; it is passed to `agent::run_attempts` and never to the sandbox.
- `async fn run_once(&mut self) -> anyhow::Result<RunSummary>`:
  1. Unless dry-run, `sweep_work_dir(&state.work_dir())`.
  2. `resolve_repositories`; on error return `Err` (the outer loop logs it).
  3. For each repository in order, `list_open_prs`; per-repo errors are logged and counted as errors, and the pass continues. For each PR compute `decide`. Everything happens sequentially, one PR at a time.
  4. `Skip` → count skipped; log at most one line for visible decisions (untrusted skips need no line).
  5. `Wait` → count skipped, log the reason.
  6. `Merge` → if dry-run log "would merge {repo}#{n}" and continue. Otherwise call `merge_pull_request(repo, number, head_oid, merge_method)`. Success → record `PrRecord { status: Merged, head_oid: pr.head_oid, attempts: previous attempts for this head or 0, last_error: None, updated_at }`, count merged, log. Refusal or error → count errors and log; no state write.
  7. `Agent` → state gating: key `"{repo}#{number}"`. If an existing record has `head_oid == pr.head_oid`: `Merged` or `Escalated` → skip; `AgentSucceeded` with `attempts >= max_attempts` → persist `Escalated` and count escalated; `AgentSucceeded` otherwise → continue this episode with `prior_attempts = record.attempts`. A record with a different `head_oid` starts a new episode with `prior_attempts = 0`. If dry-run log "would run agent for {repo}#{n}" and continue. Otherwise: `workspace::clone_pr(...)` (error → log, count error, continue), then `agent::run_attempts(..., prior_attempts)` and always `workspace::cleanup` afterwards. `Succeeded { new_head }` → record `AgentSucceeded { head_oid: new_head, attempts: attempts_used }`, count agent_succeeded, log. `Failed { last_error }` → record `Escalated { head_oid: pr.head_oid, attempts: attempts_used, last_error }` and count escalated, log.
  8. Log a one-line summary.

`AgentResult::Failed` is terminal: attempts exhausted or push failed. All other failures loop inside `agent.rs`.

## Application shell (`main.rs`)

Parse arguments, load config, read token from env, read the model API key from the variable named by `agent.api_key_env` when `agent.enabled && agent.mode == AgentMode::Host` and not `--dry-run` (missing or blank is exit 2 naming the variable), create state store, build sandbox (env allowlist from `cfg.agent.env`, always excluding the GitHub token variable and, in host mode, the model API key variable), build `Github`, build `Engine`, then either run one pass (`--once`) or loop. On a pass error log to stderr and keep going. Ctrl-C ends the loop cleanly (exit 0).

## Non-goals

- No GitLab, Gitea, or other forges in this version.
- No GitHub App authentication; a token in an environment variable is enough.
- No approval reviews, no branch-protection bypass, no force pushes.
- No queue or daemon manager; one process per state directory.
- No Windows or macOS host support; the host is Linux. The agent itself can run in any Linux container image, or through the custom sandbox wrapper for other runtimes such as a virtual machine.
- No host-agent streaming, reasoning effort config, context compaction, images, or MCP tools in this phase; the host agent is a single non-streaming bash-tool loop using `openrouter-rs` with a model-editable transcript, a reported-cost budget cap, and one sandbox session (one container on the container backend) per attempt.
