# minion-maintainer design

minion-maintainer is a small, Linux-only helper that watches open pull requests on GitHub repositories owned by configured accounts. It does deterministic work: it lists open pull requests from trusted authors, optionally merges ones that are completely green and low-risk, and otherwise prepares a throwaway clone and runs a coding agent inside a [microsandbox](https://github.com/superradcompany/microsandbox) microVM so the agent can fix the failing pull request in an environment matching the repository's toolchain. Minion is the agent: it talks to an OpenRouter-compatible model API itself (the API key stays on the host and never enters the VM) and executes the model's `bash` tool calls in the microVM; the loop is modelled on [FreeHand](https://github.com/microsoft/FreeHand). It confirms the agent actually produced a verified commit, restarts the agent when an attempt is not acceptable, and removes all temporary artifacts when the job is finished. MicroVMs are the only sandbox: there is no host, container, or custom-wrapper backend and no external agent CLI mode.

Only one agent job runs at a time, so each repository has at most one pull request in flight.

## Package

- Package and binary name: `minion-maintainer`, version `0.1.0`, edition 2024, `rust-version = "1.94"` (required by the sqlx 0.9 crates in `microsandbox 0.8.7`'s dependency tree; `openrouter-rs 0.31.0` requires 1.93).
- `[lints.rust] unsafe_code = "forbid"`.
- Dependencies, and nothing else: `anyhow = "1"`, `microsandbox = { version = "0.8.7", default-features = false, features = ["local", "net"] }`, `openrouter-rs = "0.31"`, `reqwest = { version = "0.13", default-features = false, features = ["json", "rustls-no-provider"] }`, `rustix = { version = "1", features = ["fs"] }`, `rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `tokio = { version = "1", features = ["fs", "io-util", "macros", "net", "process", "rt-multi-thread", "signal", "time"] }`, `toml = "1"`. `rustix` (safe wrappers, Apache-2.0/MIT, already in the lockfile through `tempfile`) provides the `openat`/`mkdirat`/`renameat`/`unlinkat`/`fstat` calls the host agent's transcript I/O needs; `unsafe` stays forbidden. `microsandbox` with `local` + `net` (and without `download-binaries` or `embed-binaries`, so the host's `msb` runtime and `libkrunfw` are used from `MSB_HOME` / `~/.microsandbox` at runtime) provides the microVM SDK; `net` is required because the crate does not compile without it. Because the SDK's future types are deep, the binary and the engine test enable `#![recursion_limit = "256"]`. Its dependency tree brings extra licenses (`BSD-2-Clause`, `CC0-1.0`, `MPL-2.0`, `Zlib`, all allowed in `deny.toml`) and four unmaintained-crate advisories that are ignored with comments in `deny.toml` and `.cargo/audit.toml`.
- TLS: before any HTTP client is built, install the ring crypto provider once with `#[allow(deprecated)] rustls::crypto::ring::default_provider().install_default()`. `reqwest` needs a process-wide provider because of the `rustls-no-provider` feature. `openrouter-rs` enables reqwest's `rustls` feature (aws-lc-rs), so the build also compiles `aws-lc-sys` alongside `ring` (both use cc-rs by default; no cmake needed); both providers end up in the binary, and ring is the installed default.
- The manifest's `rust-version` is `"1.94"` (the newest requirement in the dependency graph); the pinned toolchain is stable (`rust-toolchain.toml`, currently 1.99). `microsandbox 0.8.7` uses edition 2024 and builds on that toolchain.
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
trigger = "ci_failed"             # ci_failed | all
# instructions = "..."            # inline extra instructions for the agent
# instructions_file = "agent.md"  # file with extra instructions; not together with instructions
max_attempts = 2
timeout_secs = 1800
verify_command = []               # argv run in the microVM after the agent finishes; empty skips it
# model = "anthropic/claude-sonnet-4" # required (non-blank) when enabled
# api_key_env = "OPENROUTER_API_KEY"  # host env var holding the model API key
# api_url = "https://openrouter.ai/api/v1"
# max_turns = 60
# bash_timeout_secs = 120
# max_cost_usd = 5.0

[sandbox]
image = "buildpack-deps:bookworm-scm" # required OCI image the microVM boots (bash, git, toolchain)
# cpus = 2                        # optional vCPUs, >= 1; unset uses the SDK default
# memory_mib = 1024               # optional memory in MiB, >= 1; unset uses the SDK default
```

Defaults: `poll_interval_secs = 300`, `token_env = "GITHUB_TOKEN"`, `api_url = "https://api.github.com"`, `git_base_url = "https://github.com"`, `auto_merge.enabled = false`, `auto_merge.require_all_checks = true`, `auto_merge.max_changed_files = 0`, `auto_merge.merge_method = "squash"`, `agent.enabled = false`, `agent.trigger = "ci_failed"`, `agent.max_attempts = 2`, `agent.timeout_secs = 1800`, `agent.model = None`, `agent.api_key_env = "OPENROUTER_API_KEY"`, `agent.api_url = "https://openrouter.ai/api/v1"`, `agent.max_turns = 60`, `agent.bash_timeout_secs = 120`, `agent.max_cost_usd = None` (unlimited), `sandbox.image = ""` (required, so always rejected when unset), `sandbox.cpus = None`, `sandbox.memory_mib = None`.

Validation errors: at least one of `owners` or `repositories`; repository entries are `owner/name`; `auto_merge.merge_method` is one of merge/squash/rebase; `agent.model` non-blank when agent is enabled; `agent.api_key_env` and `agent.api_url` non-blank; `instructions` and `instructions_file` not both set; `instructions_file` must exist when set; `max_attempts >= 1`; `timeout_secs >= 1`; `max_turns >= 1`; `bash_timeout_secs >= 1`; `max_cost_usd` finite and greater than 0 when set; `poll_interval_secs >= 1`; `sandbox.image` non-blank; `sandbox.cpus >= 1` when set; `sandbox.memory_mib >= 1` when set; unknown fields are rejected (including the removed `agent.mode`, `agent.command`, `agent.env`, `sandbox.backend`, `sandbox.runtime`, `sandbox.extra_args`, `sandbox.command`).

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

- `clone_pr(opts: &CloneOptions<'_>) -> anyhow::Result<Workspace>`: create a unique directory under `work_root` (sanitize key to `[A-Za-z0-9._-]`, add unix seconds and pid), clone with git: `git clone --depth 50 --branch <head_ref> --single-branch <url> <dir>` where `<url>` is `{git_base_url trimmed of trailing /}/{repo}.git`. When `git_base_url` starts with `https://` and token is non-empty, authenticate with `GIT_CONFIG_COUNT=1`, `GIT_CONFIG_KEY_0=http.extraheader`, `GIT_CONFIG_VALUE_0=Authorization: Basic <base64("x-access-token:<token>")>` (GitHub's git HTTPS endpoint rejects the token as a Bearer header) in the git process environment (never put the token in argv). Local `file://` test remotes get no auth config. After cloning: verify `git rev-parse HEAD` equals `head_oid` (otherwise remove the clone and error "remote head changed"), set local `user.name = "minion-maintainer"` and `user.email = "minion-maintainer@users.noreply.github.com"`.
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

pub struct Sandbox { /* SandboxConfig clone */ }
pub struct SandboxSession { /* microsandbox::Sandbox handle, name, host workdir, finished */ }
pub enum Executor<'a> { Session(&'a mut SandboxSession), /* cfg(test) only: Scripted(&'a mut ScriptedExecutor) */ }
```

- `Sandbox::new(cfg: &SandboxConfig) -> anyhow::Result<Sandbox>` validates (non-blank `image`, `cpus >= 1`, `memory_mib >= 1` when set) and stores configuration. `config(&self) -> &SandboxConfig`.
- `async fn session(&self, workdir: &Path, name: &str) -> anyhow::Result<SandboxSession>` validates `name` with `microsandbox::validate_sandbox_name` (alphanumeric first character, then alphanumerics, `.`, `-`, `_`, at most 128 bytes), resolves `workdir` to an absolute host path, and boots one microVM: `Sandbox::builder(name).image(image)[.cpus(n)][.memory(mib)].workdir("/work").volume("/work", |m| m.bind(workdir)).env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "safe.directory").env("GIT_CONFIG_VALUE_0", "*").ephemeral(true).replace().create().await`. `replace()` removes a stale sandbox with the same name; `ephemeral(true)` removes it on stop; the `GIT_CONFIG_*` environment makes git inside the VM accept the bind mount owned by the host user. SDK errors are wrapped with context naming the VM and image. Image pulls happen inside `create()` on first use and are cached by microsandbox. The VM only sees what its image contains: no host environment variables, no GitHub token, and no model API key are forwarded.
- `SandboxSession::name(&self) -> &str`, `workdir(&self) -> &Path` (the host workspace path bound at `/work`).
- `async fn run(&mut self, argv: &[String], stdin: Option<&str>, timeout: Duration) -> anyhow::Result<CommandOutput>`: requires non-empty `argv`; `argv[0]` is the program (no shell) and `argv[1..]` its arguments; runs `vm.exec_with(argv[0], |e| e.args(argv[1..]).cwd("/work").timeout(timeout)[.stdin_bytes(stdin)])`. `Ok(out)` maps to `exit_code: Some(out.status().code)`, `success: out.status().success`, `timed_out: false`, and lossy UTF-8 stdout/stderr. `Err(MicrosandboxError::ExecTimeout(_))` maps to `CommandOutput::timed_out()` (`exit_code: None, success: false, timed_out: true`, empty output). Any other SDK error (for example a program that cannot be spawned) is `Err` with context naming the program.
- `async fn finish(&mut self)`: stops then destroys the VM, logging and ignoring stop errors and ignoring `SandboxNotFound` on destroy (the stop of an ephemeral sandbox may already have removed it); idempotent (a second call is a no-op).
- `attempt_sandbox_name(pid: u32, seq: u64) -> String` and `next_sandbox_name() -> String`: `minion-<pid>-<seq>` with a process-wide atomic sequence, valid sandbox names well under the 128-byte limit.
- `Executor<'a>` is the small seam used by `host_agent` and `agent`: `Session(&mut SandboxSession)` in production, and under `#[cfg(test)]` `Scripted(&mut ScriptedExecutor)` (a closure returning canned `CommandOutput`s that records `(argv, stdin, timeout)`). `Executor::run(&mut self, argv, stdin, timeout)` dispatches to the session or the scripted executor.

## Agent loop (`agent.rs`)

```rust
pub enum AgentOutcome { Succeeded { new_head: String }, Failed { last_error: String } }
pub struct AgentResult { pub outcome: AgentOutcome, pub attempts_used: u32, pub attempts_this_run: u32 }
```

- `async fn run_attempts(workspace: &Workspace, pr: &PullRequest, cfg: &Config, sandbox: &Sandbox, token: &str, api_key: Option<&str>, prior_attempts: u32) -> AgentResult`.
- Loop `attempt` from `prior_attempts + 1` to `cfg.agent.max_attempts` inclusive. Each attempt (`run_one_attempt`): boot a fresh microVM with `sandbox.session(workspace.path(), &next_sandbox_name())`; a boot failure is the retryable feedback "failed to start microVM: ...". Run the attempt in `run_session_attempt` with `Executor::Session(&mut session)`, then always `session.finish().await` on every outcome (success, failure, error, timeout).
- `run_session_attempt`: build the prompt with `prompt::build_prompt(pr, instructions, attempt, previous_feedback)`. Require `api_key` (missing is the retryable feedback "model API key not configured") and call `host_agent::run_attempt(workspace.path(), cfg, executor, api_key, &prompt, timeout)`; its errors become the retryable feedback "agent failed: ...". The attempt is acceptable only when: the loop returned without error; `workspace.new_head()` returns `Some(sha)`; and, when `verify_command` is non-empty, `executor.run(&verify_command, None, timeout)` in the same VM exits 0. If acceptable, `workspace.push(token)`; a successful push returns `Succeeded { new_head }` with `attempts_used = attempt`. A failed push ends the loop immediately as `Failed` (do not retry a rejected push).
- Any other failure builds a short feedback string for the next attempt (what failed: no new commit, verify exit code or timeout, plus a tail of the last ~2000 chars of stderr/stdout of the failing command), and continues. When attempts run out return `Failed { last_error }` with `attempts_used = cfg.agent.max_attempts` (or `prior_attempts` when the loop body never ran). `attempts_this_run` counts invocations in this call.
- Extra instructions: `cfg.agent.instructions`, else contents of `instructions_file`, else none.
- Unit tests: pure helpers (`load_instructions`, `output_tail`, `with_output_tail`, `prior_attempts_at_limit_runs_no_attempts`) run without KVM; the full attempt loop tests are `#[ignore = "requires KVM and a microsandbox runtime"]` and boot real microVMs (`buildpack-deps:bookworm-scm`) against local bare repositories while a mock OpenRouter server scripts the model's bash calls.

## Host agent (`host_agent.rs`)

`host_agent::run_attempt(workdir: &Path, cfg: &Config, executor: &mut Executor<'_>, api_key: &str, task_prompt: &str, timeout: Duration) -> anyhow::Result<String>` runs one attempt of the built-in loop and returns the model's final reply text. `workdir` is the host path of the bind-mounted workspace, used for transcript I/O; commands go through `executor` (in production a `SandboxSession`, so the VM and the host see the same files at `/work` and `<workdir>`).

- Client: `OpenRouterClient::builder().api_key(api_key).base_url(cfg.agent.api_url.trim_end_matches('/')).x_title("minion-maintainer").http_client(reqwest::Client with a 10s connect timeout).build()`. Requests go to `<api_url>/chat/completions` with `Authorization: Bearer <api_key>`. The ring rustls provider is installed first with the same helper pattern as `github.rs` (installing twice is a no-op).
- Conversation: the system message `Message::new(Role::System, SYSTEM_PROMPT)` is kept separate; the rest of the conversation is the transcript, a `Vec<Message>` starting with the task prompt (`prompt::build_prompt(...)`). Requests send the system message followed by the transcript items. `SYSTEM_PROMPT` is a concise runtime description (~230 words, modelled on FreeHand's `prompt.md`): a minimal loop, one `bash` tool executing commands in a Linux microVM as `bash -lc` in the repository root (`/work`, the working directory), output truncated in the middle at 40,000 characters, the model-editable context file at `.git/minion/transcript.json` (relative to the repository root; the framework writes it after every turn and an edited version is what gets sent next), a `[harness]` status line after each turn, make the smallest fix, commit on the current branch, leave the working tree clean, do not push (minion pushes from the host), and reply without calling a tool to finish.
- Transcript file: always on. Stored at `<workdir>/.git/minion/transcript.json` on the host (inside `.git` so `git status` stays clean; the microVM mounts the workspace at `/work`, so the model sees and edits the same file at the same relative path inside the VM). On disk it is a pretty-printed JSON array of OpenRouter chat messages (the non-system items, `Vec<openrouter_rs::api::chat::Message>`), so the model can rewrite it through `bash`. It is written with an atomic temp-file-then-rename (`transcript.json.tmp`) at initialization before the first model call, after each assistant message, after each tool result, after each status note, and after adopting an edit; the `.git/minion` directory is created on first write. Because the sandboxed model controls `.git/minion` and may leave processes running, transcript I/O never re-resolves a path across a check and a use: it works relative to directory descriptors opened with `O_NOFOLLOW | O_DIRECTORY` (`openat` from the workspace, then `.git`, then `.git/minion`, created one component at a time with `mkdirat`), the transcript is opened with `O_NOFOLLOW | O_NONBLOCK` and classified with `fstat` on that descriptor (regular file only, at most 64 MiB, and reads are capped at the same limit), the temp file is created with `O_CREAT | O_EXCL | O_NOFOLLOW` after unlinking any leftover entry, and `renameat` replaces the transcript inside the opened directory (an empty directory planted at that path is removed and the rename retried). A symlink, FIFO, directory, unreadable or oversized file is reported to the model as `could not be loaded (<reason>); the previous transcript is used.` and the next save replaces it with a regular transcript file; an unreadable `.git/minion` directory fails the attempt when saving.
- Transcript edits: before each model call (and after each tool result, mid-turn), the file is re-read. If its bytes differ from what minion last wrote, it is parsed as `Vec<Message>` and must not contain a `system` message (the system prompt is fixed); a valid edit is adopted (the current turn's assistant messages and tool results are kept after the edited items unless the edit already contains them), a `[harness] loaded your edited transcript.json (<before> -> <after> items).` note is appended as a user message, and the file is rewritten; an edit that cannot be parsed keeps the previous transcript and appends `[harness] transcript.json was edited but could not be loaded (<err>); the previous transcript is used.`. The last accepted snapshot (the items of the last successful model request, refreshed at the end of each clean turn) is kept so a rejected edit can be restored with the current turn's items.
- Rejection revert: a model call that fails with an `OpenRouterError::Api` 4xx other than 408/429 while an adopted edit is pending is treated as the API rejecting the edited transcript. Minion restores the last accepted snapshot plus the current turn's items, appends `[harness] your edited transcript was rejected by the API (<reason>); the previous transcript was restored.` as a user message, writes the transcript, and retries the same turn once (a second rejection fails the attempt with the model request error). Other errors propagate unchanged; the restore-retry happens at most once per turn because the pending flag is cleared on restore.
- Tool: one function tool `bash` with schema `{type: object, properties: {command: {type: string}, timeout_s: {type: integer}}, required: ["command"], additionalProperties: false}`. Each turn builds `ChatCompletionRequest::builder().model(model).messages(messages.clone()).tools(vec![bash]).tool_choice_auto().parallel_tool_calls(false).build()` and sends it non-streaming with `client.chat().create(&request)`.
- Retries: a model request is wrapped in `tokio::time::timeout(remaining, ...)` against the attempt deadline `Instant::now() + timeout`. HTTP 408/429/5xx (`ApiErrorContext::is_retryable`) and `HttpRequestErrorKind::Timeout`/`Connect` are retried up to 3 total attempts with 1s then 2s backoff (a server `Retry-After` is honored up to 10s, and every sleep is clamped to the remaining time); anything else fails the attempt immediately with `model request failed: <err>`.
- Response handling: a successful response marks the transcript as accepted and accounts usage into per-attempt totals (last `prompt_tokens` as the context size; `input`/`cached`/`output` tokens accumulated; `cost` summed when present with `cost_known` tracking whether any response reported one). `choices.first()` must exist and have a non-streaming `message`; a choice `error` fails the attempt. `finish_reason` `length` fails with "model response was truncated (finish_reason=length)", `content_filter` and `error` fail with their own messages; other reasons are accepted. When the choice has no tool calls (including `stop`), the assistant message is appended via `Message::try_from(message)` and the trimmed content is returned (empty content is allowed; the engine's new-commit check decides); a final reply is never blocked by the cost cap. When there are tool calls, and `agent.max_cost_usd` is set and accumulated cost is over it, the attempt fails with `cost limit exceeded ($X > $Y)` before any tool runs or another model call is made. Otherwise the assistant message is appended via `Message::try_from` (preserving reasoning fields for tool-call continuity), each tool call runs in order, and its result is appended with `Message::tool_response_named(id, name, result)`; after each tool result the transcript is re-read for edits and written.
- Tool call execution: unknown tool names return "unknown tool <name>". `bash` arguments are parsed from `arguments_json()`: invalid JSON, non-object, missing/non-string `command`, or non-integer `timeout_s` return explanatory text (`bash: ...; nothing was run`) as the tool result instead of failing. `timeout_s` is optional (default `cfg.agent.bash_timeout_secs`), clamped to 1..=86400, then clamped to the remaining attempt time; no remaining time fails the attempt. The command runs as `executor.run(["bash", "-lc", command], None, timeout)` (inside the attempt's microVM at `/work`, `bash -lc` via `argv[0]`/`argv[1..]` without a host shell). Result text is `$ <command>\n<combined stdout then stderr>` (trailing newlines trimmed) truncated in the middle to `MAX_TOOL_OUTPUT_CHARS = 40_000` characters with the marker `\n…[N chars truncated]…\n`, followed by `[exit <code>, <secs>s]`, `[exit unknown, <secs>s]` when signalled, or `[killed after <timeout>s timeout]` when the VM command timed out; an executor `Err` becomes `bash: <error>` as the tool result.
- After the tool results of a turn, a `[harness] turn N | context P tokens | total in I (cached C) out O tokens | $cost | E min elapsed` status line is appended as a user message, where `P` is the last response's `prompt_tokens`, `I`/`C`/`O` are accumulated across the attempt's responses, `cost` is `${cost:.2}` when any response reported one (otherwise `cost unknown`), and `E` is elapsed attempt time in minutes. Progress lines go to stderr: `host-agent: turn N: bash <preview>` (command whitespace flattened and truncated to 80 chars) and the exit/timeout tail, plus transcript load/rejection lines; full tool output and API keys are never logged.
- Loop budget: up to `cfg.agent.max_turns` model turns; exhausting it returns "model reached max_turns (N) without finishing". The attempt deadline applies before every model request and every tool call; expiry returns "host agent timed out after Ns". When `agent.max_cost_usd` is set, exceeding it after a response with tool calls fails the attempt with `cost limit exceeded ($X > $Y)` before running the tools. Every error is returned to `agent.rs` as retryable attempt feedback.
- No streaming, reasoning effort config, context compaction, images, or persistent VM sessions in this phase.
- Unit tests run the loop against a mock OpenRouter server with a scripted executor that executes commands on the host (no KVM needed); one VM-backed test (`vm_bash_tool_call_edits_the_bind_mounted_workspace`, ignored by default) runs the same loop in a real microVM.

## Prompt (`prompt.rs`)

`build_prompt(pr: &PullRequest, instructions: Option<&str>, attempt: u32, previous_feedback: Option<&str>) -> String` produces plain text with: a one-paragraph task statement ("You are in a throwaway clone of {repo}..."), PR facts (repo, number, url, title, author, head branch, base branch), what is failing (failed check names from `tally_checks`, or "merge conflicts"/"branch is behind" when no failed checks), built-in rules (work only inside the current directory; make the smallest change that makes the failing checks pass; do not revert, downgrade, or replace the dependency update the pull request is for; do not disable or delete tests; commit on the current branch; do not push; leave the working tree clean), the attempt number, user instructions when present, and previous attempt feedback when present. Tests check the dynamic parts and the feedback section.

## Engine (`engine.rs`)

```rust
pub struct Engine { /* cfg, gh, state, sandbox, token, model_api_key, dry_run */ }
pub struct RunSummary { pub repos: usize, pub prs: usize, pub merged: usize, pub agent_succeeded: usize, pub escalated: usize, pub skipped: usize, pub errors: usize }
```

- `Engine::new(cfg: Config, gh: Github, state: StateStore, sandbox: Sandbox, token: String, model_api_key: Option<String>, dry_run: bool) -> Engine`. `model_api_key` is the model API key when `agent.enabled`, otherwise `None`; it is passed to `agent::run_attempts` and never to a microVM.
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

Parse arguments, load config, read token from env, read the model API key from the variable named by `agent.api_key_env` when `agent.enabled` and not `--dry-run` (missing or blank is exit 2 naming the variable), create state store, build sandbox (`Sandbox::new(&cfg.sandbox)`), build `Github`, build `Engine`, then either run one pass (`--once`) or loop. On a pass error log to stderr and keep going; Ctrl-C/SIGTERM ends the loop cleanly (exit 0).

## Non-goals

- No GitLab, Gitea, or other forges in this version.
- No GitHub App authentication; a token in an environment variable is enough.
- No approval reviews, no branch-protection bypass, no force pushes.
- No queue or daemon manager; one process per state directory.
- No Windows or macOS host support; the host is Linux. The sandbox is always a microsandbox microVM booted from an OCI image; there is no host, container, or custom-wrapper execution mode and no external agent CLI mode.
- No host-agent streaming, reasoning effort config, context compaction, images, MCP tools, or persistent VM sessions in this phase; the agent is a single non-streaming bash-tool loop using `openrouter-rs` with a model-editable transcript and a reported-cost budget cap.
