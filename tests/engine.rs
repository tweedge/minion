use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use minion_maintainer::config::{AgentMode, Config};
use minion_maintainer::engine::{Engine, RunSummary};
use minion_maintainer::github::Github;
use minion_maintainer::sandbox::Sandbox;
use minion_maintainer::state::{PrRecord, PrStatus, StateStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedReadHalf;

// ---------------------------------------------------------------------------
// Mock GitHub server: routes every request by method + path against shared,
// test-mutable state so a single server handles any number of requests.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    reason: &'static str,
    body: String,
}

impl MockResponse {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            body: body.into(),
        }
    }

    fn with_status(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into(),
        }
    }
}

struct MockData {
    owner: String,
    repos: Vec<String>,
    /// GraphQL response body per "owner/name" repository key.
    graphql: BTreeMap<String, Value>,
    merge: Option<MockResponse>,
}

struct MockServer {
    url: String,
    data: Arc<Mutex<MockData>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockServer {
    async fn start(owner: &str, repos: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = Arc::new(Mutex::new(MockData {
            owner: owner.to_string(),
            repos: repos.iter().map(|repo| (*repo).to_string()).collect(),
            graphql: BTreeMap::new(),
            merge: None,
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));

        let loop_data = Arc::clone(&data);
        let loop_requests = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&loop_data);
                let requests = Arc::clone(&loop_requests);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let Some(request) = read_request(&mut reader).await else {
                        return;
                    };
                    let response = route(&data.lock().unwrap(), &request);
                    requests.lock().unwrap().push(request);
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response.status,
                        response.reason,
                        response.body.len()
                    );
                    let _ = write_half.write_all(head.as_bytes()).await;
                    let _ = write_half.write_all(response.body.as_bytes()).await;
                    let _ = write_half.shutdown().await;
                });
            }
        });

        Self {
            url: format!("http://{addr}"),
            data,
            requests,
        }
    }

    fn set_prs(&self, repo: &str, nodes: Vec<Value>) {
        let body = json!({
            "data": {
                "repository": {
                    "pullRequests": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": nodes,
                    }
                }
            }
        });
        self.data
            .lock()
            .unwrap()
            .graphql
            .insert(repo.to_string(), body);
    }

    fn set_graphql_error(&self, repo: &str, message: &str) {
        let body = json!({"errors": [{"message": message}], "data": null});
        self.data
            .lock()
            .unwrap()
            .graphql
            .insert(repo.to_string(), body);
    }

    fn set_merge_response(&self, response: MockResponse) {
        self.data.lock().unwrap().merge = Some(response);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn requests_with_method(&self, method: &str) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.method == method)
            .collect()
    }
}

fn route(data: &MockData, request: &RecordedRequest) -> MockResponse {
    let path = request.path.split('?').next().unwrap_or("");

    if request.method == "GET" && path == format!("/users/{}", data.owner) {
        return MockResponse::ok(json!({"login": data.owner, "type": "User"}).to_string());
    }
    if request.method == "GET" && path == format!("/users/{}/repos", data.owner) {
        let repos: Vec<Value> = data
            .repos
            .iter()
            .map(|full_name| json!({"full_name": full_name, "fork": false, "archived": false}))
            .collect();
        return MockResponse::ok(Value::Array(repos).to_string());
    }
    if request.method == "POST" && path == "/graphql" {
        let Ok(body) = serde_json::from_str::<Value>(&request.body) else {
            return MockResponse::with_status(400, "Bad Request", "{}");
        };
        let owner = body["variables"]["owner"].as_str().unwrap_or("");
        let name = body["variables"]["name"].as_str().unwrap_or("");
        let key = format!("{owner}/{name}");
        return match data.graphql.get(&key) {
            Some(response) => MockResponse::ok(response.to_string()),
            None => MockResponse::ok(
                json!({"errors": [{"message": format!("no PRs scripted for {key}")}]}).to_string(),
            ),
        };
    }
    if request.method == "PUT" && path.starts_with("/repos/") && path.ends_with("/merge") {
        return data.merge.clone().unwrap_or_else(|| {
            MockResponse::ok(
                json!({"merged": true, "message": "Pull Request successfully merged"}).to_string(),
            )
        });
    }
    MockResponse::with_status(
        404,
        "Not Found",
        json!({"message": "Not Found"}).to_string(),
    )
}

async fn read_request(reader: &mut BufReader<OwnedReadHalf>) -> Option<RecordedRequest> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await.ok()?;
    }

    Some(RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

// ---------------------------------------------------------------------------
// Mock OpenRouter server: replays scripted chat completion replies in order.
// ---------------------------------------------------------------------------

struct MockModelServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockModelServer {
    async fn start(replies: Vec<(u16, &'static str, Value)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let loop_requests = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut replies = replies.into_iter();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&loop_requests);
                let (status, reason, reply) = replies.next().unwrap_or_else(|| {
                    (
                        500,
                        "Internal Server Error",
                        json!({"error": {"message": "unexpected model request"}}),
                    )
                });
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let Some(request) = read_request(&mut reader).await else {
                        return;
                    };
                    requests.lock().unwrap().push(request);
                    let body = reply.to_string();
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = write_half.write_all(head.as_bytes()).await;
                    let _ = write_half.write_all(body.as_bytes()).await;
                    let _ = write_half.shutdown().await;
                });
            }
        });
        Self {
            url: format!("http://{addr}"),
            requests,
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn model_tool_call_reply(id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "id": "mock",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
}

fn model_text_reply(content: &str) -> Value {
    json!({
        "id": "mock",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 20, "completion_tokens": 3, "total_tokens": 23}
    })
}

// ---------------------------------------------------------------------------
// Local git fixture: bare repo at <tmp>/owner/repo.git with the PR branch.
// ---------------------------------------------------------------------------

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

const BRANCH: &str = "dependabot/fix";

struct GitFixture {
    bare: PathBuf,
    head_oid: String,
}

impl GitFixture {
    fn new(tmp: &Path) -> Self {
        let bare = tmp.join("owner").join("repo.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        git_ok(
            tmp,
            &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        let seed = tmp.join("seed");
        git_ok(tmp, &["init", "-b", "main", seed.to_str().unwrap()]);
        commit_file(&seed, "file.txt", "base\n", "initial");
        git_ok(&seed, &["checkout", "-q", "-b", BRANCH]);
        commit_file(&seed, "file.txt", "base\npr\n", "pr change");
        git_ok(
            &seed,
            &[
                "push",
                "-q",
                bare.to_str().unwrap(),
                &format!("HEAD:refs/heads/{BRANCH}"),
            ],
        );
        let head_oid = git_ok(&seed, &["rev-parse", "HEAD"]);
        Self { bare, head_oid }
    }

    fn bare_head(&self) -> String {
        git_ok(
            self.bare.parent().unwrap().parent().unwrap(),
            &[
                "--git-dir",
                self.bare.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{BRANCH}"),
            ],
        )
    }

    fn bare_file(&self, name: &str) -> String {
        git_ok(
            self.bare.parent().unwrap().parent().unwrap(),
            &[
                "--git-dir",
                self.bare.to_str().unwrap(),
                "show",
                &format!("refs/heads/{BRANCH}:{name}"),
            ],
        )
    }
}

// ---------------------------------------------------------------------------
// Config + fixture helpers.
// ---------------------------------------------------------------------------

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

struct ConfigSpec {
    owners: Vec<String>,
    repositories: Vec<String>,
    auto_merge: bool,
    agent: bool,
    agent_mode: &'static str,
    agent_command: Vec<String>,
    agent_model: Option<&'static str>,
    agent_api_url: Option<String>,
    agent_max_cost_usd: Option<f64>,
    verify_command: Vec<String>,
    max_attempts: u32,
    sandbox_backend: &'static str,
    sandbox_runtime: Option<String>,
}

impl Default for ConfigSpec {
    fn default() -> Self {
        Self {
            owners: Vec::new(),
            repositories: strings(&["owner/repo"]),
            auto_merge: false,
            agent: false,
            agent_mode: "external",
            agent_command: strings(&[
                "sh",
                "-c",
                "echo fixed >> file.txt && git add -A && git commit -qm fix",
            ]),
            agent_model: None,
            agent_api_url: None,
            agent_max_cost_usd: None,
            verify_command: Vec::new(),
            max_attempts: 2,
            sandbox_backend: "custom",
            sandbox_runtime: None,
        }
    }
}

fn load_config(dir: &Path, api_url: &str, git_base_url: &str, spec: &ConfigSpec) -> Config {
    let owners = serde_json::to_string(&spec.owners).unwrap();
    let repositories = serde_json::to_string(&spec.repositories).unwrap();
    let command = serde_json::to_string(&spec.agent_command).unwrap();
    let mut agent_extra = String::new();
    if let Some(model) = spec.agent_model {
        agent_extra.push_str(&format!("model = \"{model}\"\n"));
    }
    if let Some(model_api_url) = &spec.agent_api_url {
        agent_extra.push_str(&format!("api_url = \"{model_api_url}\"\n"));
    }
    if let Some(max_cost) = spec.agent_max_cost_usd {
        agent_extra.push_str(&format!("max_cost_usd = {max_cost}\n"));
    }
    if !spec.verify_command.is_empty() {
        let verify = serde_json::to_string(&spec.verify_command).unwrap();
        agent_extra.push_str(&format!("verify_command = {verify}\n"));
    }
    let sandbox = if spec.sandbox_backend == "container" {
        let runtime = spec.sandbox_runtime.as_deref().unwrap_or("docker");
        format!(
            "[sandbox]\nbackend = \"container\"\nimage = \"example/agent:1\"\nruntime = \"{runtime}\"\n"
        )
    } else {
        "[sandbox]\nbackend = \"custom\"\ncommand = [\"sh\", \"-c\", \"exec \\\"$@\\\"\", \"wrap\"]\n"
            .to_string()
    };
    let text = format!(
        r#"poll_interval_secs = 60
state_dir = "state"

[github]
api_url = "{api_url}"
git_base_url = "{git_base_url}"
owners = {owners}
repositories = {repositories}
trusted_authors = ["dependabot[bot]", "tweedge"]

[auto_merge]
enabled = {auto_merge}
merge_method = "squash"

[agent]
enabled = {agent}
mode = "{agent_mode}"
command = {command}
max_attempts = {max_attempts}
timeout_secs = 30
{agent_extra}
{sandbox}"#,
        auto_merge = spec.auto_merge,
        agent = spec.agent,
        agent_mode = spec.agent_mode,
        max_attempts = spec.max_attempts,
    );
    let path = dir.join("config.toml");
    std::fs::write(&path, text).unwrap();
    Config::load(&path).unwrap()
}

fn build_engine(cfg: Config, dry_run: bool) -> Engine {
    let state_dir = cfg.resolved_state_dir();
    let state = StateStore::open(&state_dir).unwrap();
    let sandbox = Sandbox::new(&cfg.sandbox, &cfg.agent.env).unwrap();
    let gh = Github::new(&cfg.github.api_url, "test-token".to_string()).unwrap();
    let model_api_key = (cfg.agent.mode == AgentMode::Host).then(|| "test-model-key".to_string());
    Engine::new(
        cfg,
        gh,
        state,
        sandbox,
        "test-token".to_string(),
        model_api_key,
        dry_run,
    )
}

struct Fixture {
    tmp: TempDir,
    git: GitFixture,
    mock: MockServer,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let git = GitFixture::new(tmp.path());
        let mock = MockServer::start("owner", &["owner/repo"]).await;
        Self { tmp, git, mock }
    }

    fn git_base_url(&self) -> String {
        format!("file://{}", self.tmp.path().display())
    }

    fn state_dir(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn work_dir(&self) -> PathBuf {
        self.state_dir().join("work")
    }

    fn state_file(&self) -> PathBuf {
        self.state_dir().join("state.json")
    }

    fn marker(&self) -> PathBuf {
        self.tmp.path().join("agent-invocations.log")
    }

    fn agent_invocations(&self) -> usize {
        std::fs::read_to_string(self.marker())
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    fn engine(&self, spec: &ConfigSpec, dry_run: bool) -> Engine {
        let cfg = load_config(self.tmp.path(), &self.mock.url, &self.git_base_url(), spec);
        build_engine(cfg, dry_run)
    }

    fn open_state(&self) -> StateStore {
        StateStore::open(&self.state_dir()).unwrap()
    }

    fn status_record(&self, key: &str) -> PrRecord {
        self.open_state()
            .get(key)
            .cloned()
            .unwrap_or_else(|| panic!("missing state record for {key}"))
    }

    fn work_dir_entries(&self) -> usize {
        std::fs::read_dir(self.work_dir())
            .map(|entries| entries.count())
            .unwrap_or(0)
    }
}

/// Agent command that records each invocation in the marker file and then
/// runs `body` from the workspace.
fn counting_command(marker: &Path, body: &str) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!("echo run >> \"$0\"; {body}"),
        marker.display().to_string(),
    ]
}

fn seed_state(state_dir: &Path, prs: Value) {
    std::fs::create_dir_all(state_dir).unwrap();
    std::fs::write(
        state_dir.join("state.json"),
        json!({"prs": prs}).to_string(),
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// PR payload helpers.
// ---------------------------------------------------------------------------

fn passed_check(name: &str) -> Value {
    json!({
        "__typename": "CheckRun",
        "name": name,
        "status": "COMPLETED",
        "conclusion": "SUCCESS",
        "detailsUrl": null
    })
}

fn failed_check(name: &str) -> Value {
    json!({
        "__typename": "CheckRun",
        "name": name,
        "status": "COMPLETED",
        "conclusion": "FAILURE",
        "detailsUrl": null
    })
}

fn pr_node_with_author(
    number: u64,
    head_ref: &str,
    head_oid: &str,
    author: (&str, &str),
    merge_state: &str,
    checks: &[Value],
) -> Value {
    json!({
        "number": number,
        "title": format!("Bump foo #{number}"),
        "url": format!("https://github.com/owner/repo/pull/{number}"),
        "isDraft": false,
        "headRefName": head_ref,
        "headRefOid": head_oid,
        "baseRefName": "main",
        "isCrossRepository": false,
        "mergeable": "MERGEABLE",
        "mergeStateStatus": merge_state,
        "changedFiles": 1,
        "author": {"login": author.0, "__typename": author.1},
        "statusCheckRollup": {
            "state": "SUCCESS",
            "contexts": {"nodes": checks}
        }
    })
}

fn pr_node(
    number: u64,
    head_ref: &str,
    head_oid: &str,
    merge_state: &str,
    checks: &[Value],
) -> Value {
    pr_node_with_author(
        number,
        head_ref,
        head_oid,
        ("dependabot", "Bot"),
        merge_state,
        checks,
    )
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

// (a) Trusted PR, clean and green, auto-merge on, agent off.
#[tokio::test]
async fn merges_clean_trusted_pr_and_records_state() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            12,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        owners: strings(&["owner"]),
        repositories: vec![],
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            merged: 1,
            ..RunSummary::default()
        }
    );
    assert!(!fx.marker().exists(), "agent must not run");

    let requests = fx.mock.requests();
    let calls: Vec<(&str, &str)> = requests
        .iter()
        .map(|request| (request.method.as_str(), request.path.as_str()))
        .collect();
    assert_eq!(
        calls,
        vec![
            ("GET", "/users/owner"),
            ("GET", "/users/owner/repos?per_page=100&type=owner&page=1"),
            ("POST", "/graphql"),
            ("PUT", "/repos/owner/repo/pulls/12/merge"),
        ]
    );
    let body: Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_eq!(
        body,
        json!({"sha": fx.git.head_oid, "merge_method": "squash"})
    );

    let record = fx.status_record("owner/repo#12");
    assert_eq!(record.status, PrStatus::Merged);
    assert_eq!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 0);
    assert_eq!(record.last_error, None);
    assert!(record.updated_at > 1_700_000_000);
    assert!(!fx.work_dir().exists(), "no workspace should be created");
}

// (b) Untrusted author: nothing happens beyond listing.
#[tokio::test]
async fn untrusted_author_is_skipped_without_mutations() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node_with_author(
            3,
            BRANCH,
            &fx.git.head_oid,
            ("stranger", "User"),
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        auto_merge: true,
        agent: true,
        agent_command: counting_command(&fx.marker(), "echo fixed >> file.txt"),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            skipped: 1,
            ..RunSummary::default()
        }
    );
    let calls: Vec<(String, String)> = fx
        .mock
        .requests()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect();
    assert_eq!(calls, vec![("POST".to_string(), "/graphql".to_string())]);
    assert!(!fx.state_file().exists());
    assert!(!fx.work_dir().exists());
    assert_eq!(fx.agent_invocations(), 0);
}

// (c) Merge refused by GitHub: error counted, no state written.
#[tokio::test]
async fn merge_refusal_counts_error_and_writes_no_state() {
    let fx = Fixture::new().await;
    fx.mock.set_merge_response(MockResponse::with_status(
        422,
        "Unprocessable Entity",
        json!({"message": "Pull Request is not mergeable"}).to_string(),
    ));
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            12,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            errors: 1,
            ..RunSummary::default()
        }
    );
    let merges = fx.mock.requests_with_method("PUT");
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0].path, "/repos/owner/repo/pulls/12/merge");
    assert!(!fx.state_file().exists());
    assert!(!fx.work_dir().exists());
}

// Merge refusal reported as HTTP 200 with merged: false.
#[tokio::test]
async fn merge_refusal_with_merged_false_counts_error() {
    let fx = Fixture::new().await;
    fx.mock.set_merge_response(MockResponse::ok(
        json!({"merged": false, "message": "Head branch was modified"}).to_string(),
    ));
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            12,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            errors: 1,
            ..RunSummary::default()
        }
    );
    assert!(!fx.state_file().exists());
}

// (d) Agent path success: clone, fix, verify, push, record, clean up.
#[tokio::test]
async fn agent_fixes_failed_pr_pushes_and_records_success() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            agent_succeeded: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 1);
    assert!(fx.mock.requests_with_method("PUT").is_empty());

    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::AgentSucceeded);
    assert_ne!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 1);
    assert_eq!(record.last_error, None);

    assert_eq!(fx.git.bare_head(), record.head_oid);
    assert!(fx.git.bare_file("file.txt").contains("fixed"));
    assert_eq!(fx.work_dir_entries(), 0, "workspace must be cleaned up");
}

// (e, i) After a push, the next pass with GitHub reporting the new green head
// only skips: no second agent run.
#[tokio::test]
async fn second_run_after_success_does_not_rerun_agent() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);
    let first = engine.run_once().await.unwrap();
    assert_eq!(first.agent_succeeded, 1);
    let record = fx.status_record("owner/repo#7");
    let new_head = record.head_oid.clone();
    assert_eq!(fx.agent_invocations(), 1);

    // GitHub now reports the pushed commit with green checks.
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &new_head,
            "CLEAN",
            &[passed_check("test")],
        )],
    );
    let second = engine.run_once().await.unwrap();

    assert_eq!(
        second,
        RunSummary {
            repos: 1,
            prs: 1,
            skipped: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 1, "agent must not run again");
    assert_eq!(fx.status_record("owner/repo#7"), record);
    assert_eq!(fx.git.bare_head(), new_head);
    assert_eq!(fx.work_dir_entries(), 0);
}

// (e ii) AgentSucceeded at max attempts on the same head escalates without
// running the agent.
#[tokio::test]
async fn agent_succeeded_at_max_attempts_escalates_without_running() {
    let fx = Fixture::new().await;
    seed_state(
        &fx.state_dir(),
        json!({
            "owner/repo#7": {
                "status": "agent_succeeded",
                "head_oid": fx.git.head_oid,
                "attempts": 2,
                "last_error": null,
                "updated_at": 1
            }
        }),
    );
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            escalated: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 0, "agent must not run");
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::Escalated);
    assert_eq!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 2);
    assert_eq!(record.last_error.as_deref(), Some("attempts exhausted"));
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
    assert!(!fx.work_dir().exists());
}

// AgentSucceeded below max attempts on the same head continues the episode.
#[tokio::test]
async fn agent_succeeded_below_max_attempts_continues_episode() {
    let fx = Fixture::new().await;
    seed_state(
        &fx.state_dir(),
        json!({
            "owner/repo#7": {
                "status": "agent_succeeded",
                "head_oid": fx.git.head_oid,
                "attempts": 1,
                "last_error": null,
                "updated_at": 1
            }
        }),
    );
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            agent_succeeded: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 1, "only attempt 2 runs");
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::AgentSucceeded);
    assert_ne!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 2);
    assert_eq!(record.last_error, None);
    assert_eq!(fx.git.bare_head(), record.head_oid);
}

// An Escalated record at the same head is skipped on later passes.
#[tokio::test]
async fn escalated_record_at_same_head_skips_without_running_agent() {
    let fx = Fixture::new().await;
    seed_state(
        &fx.state_dir(),
        json!({
            "owner/repo#7": {
                "status": "escalated",
                "head_oid": fx.git.head_oid,
                "attempts": 2,
                "last_error": "boom",
                "updated_at": 1
            }
        }),
    );
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            skipped: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 0);
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::Escalated);
    assert_eq!(record.last_error.as_deref(), Some("boom"));
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
    assert!(!fx.work_dir().exists());
}

// (f) Agent that always fails escalates after max attempts.
#[tokio::test]
async fn agent_failure_escalates_after_max_attempts() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(&fx.marker(), "exit 1"),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            escalated: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 2);
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::Escalated);
    assert_eq!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 2);
    let last_error = record.last_error.unwrap_or_default();
    assert!(
        last_error.contains("exited with code Some(1)"),
        "{last_error}"
    );
    assert!(last_error.contains("Attempt 2 failed"), "{last_error}");
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
    assert_eq!(fx.work_dir_entries(), 0);
}

// (g) Dry run: no merges, no agent runs, no state writes, no work dir.
#[tokio::test]
async fn dry_run_performs_no_mutations() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![
            pr_node(
                1,
                BRANCH,
                &fx.git.head_oid,
                "CLEAN",
                &[passed_check("build")],
            ),
            pr_node(
                2,
                BRANCH,
                &fx.git.head_oid,
                "UNSTABLE",
                &[failed_check("test")],
            ),
        ],
    );
    std::fs::create_dir_all(fx.work_dir().join("stale")).unwrap();
    std::fs::write(fx.work_dir().join("stale/file.txt"), "stale").unwrap();
    let spec = ConfigSpec {
        auto_merge: true,
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, true);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 2,
            ..RunSummary::default()
        }
    );
    assert!(fx.mock.requests_with_method("PUT").is_empty());
    assert_eq!(fx.agent_invocations(), 0);
    assert!(!fx.state_file().exists());
    // The pre-existing stale workspace is left alone (no sweeping in dry-run).
    assert!(fx.work_dir().join("stale/file.txt").is_file());
    assert_eq!(fx.work_dir_entries(), 1);
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
}

// Dry run against a clean state directory creates neither state.json nor work.
#[tokio::test]
async fn dry_run_creates_no_state_or_work_dir() {
    let fx = Fixture::new().await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            1,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, true);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(summary.merged, 0);
    assert_eq!(summary.errors, 0);
    assert!(!fx.state_file().exists());
    assert!(!fx.work_dir().exists());
}

// (h) Per-repo listing failure is counted while other repos are processed.
#[tokio::test]
async fn listing_failure_for_one_repo_does_not_stop_others() {
    let fx = Fixture::new().await;
    fx.mock
        .set_graphql_error("bad/repo", "Could not resolve to a Repository");
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            5,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        repositories: strings(&["bad/repo", "owner/repo"]),
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 2,
            prs: 1,
            merged: 1,
            errors: 1,
            ..RunSummary::default()
        }
    );
    let record = fx.status_record("owner/repo#5");
    assert_eq!(record.status, PrStatus::Merged);
    let merges = fx.mock.requests_with_method("PUT");
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0].path, "/repos/owner/repo/pulls/5/merge");
}

// A repository resolution failure returns Err with context.
#[tokio::test]
async fn repository_resolution_failure_returns_error() {
    let fx = Fixture::new().await;
    let spec = ConfigSpec {
        owners: strings(&["ghost"]),
        repositories: vec![],
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let err = engine.run_once().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("failed to resolve repositories"),
        "{message}"
    );
    assert!(message.contains("ghost"), "{message}");
    assert!(!fx.state_file().exists());
}

// Clone failures are counted as errors and do not write state.
#[tokio::test]
async fn clone_failure_counts_error_without_state() {
    let fx = Fixture::new().await;
    let wrong_head = "0".repeat(40);
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &wrong_head,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_command: counting_command(
            &fx.marker(),
            "echo fixed >> file.txt && git add -A && git commit -qm fix",
        ),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            errors: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.agent_invocations(), 0);
    assert!(!fx.state_file().exists());
    assert_eq!(fx.work_dir_entries(), 0);
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
}

// Stale workspaces are swept before processing a normal pass.
#[tokio::test]
async fn stale_workspaces_are_swept_before_processing() {
    let fx = Fixture::new().await;
    std::fs::create_dir_all(fx.work_dir().join("stale/.git")).unwrap();
    std::fs::write(fx.work_dir().join("stale/file.txt"), "stale").unwrap();
    fx.mock.set_prs("owner/repo", vec![]);
    let mut engine = fx.engine(&ConfigSpec::default(), false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            ..RunSummary::default()
        }
    );
    assert!(fx.work_dir().is_dir());
    assert_eq!(fx.work_dir_entries(), 0);
}

// A sweep failure is logged and does not abort the pass.
#[tokio::test]
async fn sweep_failure_does_not_abort_the_pass() {
    let fx = Fixture::new().await;
    std::fs::create_dir_all(fx.state_dir()).unwrap();
    std::fs::write(fx.work_dir(), "not a directory").unwrap();
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            5,
            BRANCH,
            &fx.git.head_oid,
            "CLEAN",
            &[passed_check("build")],
        )],
    );
    let spec = ConfigSpec {
        auto_merge: true,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            merged: 1,
            ..RunSummary::default()
        }
    );
    assert_eq!(fx.status_record("owner/repo#5").status, PrStatus::Merged);
}

// Host-mode agent end to end: the model calls bash to edit and commit, the
// host executes it in the sandbox, verifies, pushes, and records success.
// The tool command also asserts that the transcript file already exists
// inside .git/minion before the call and does not dirty the working tree.
#[tokio::test]
async fn host_agent_fixes_failed_pr_end_to_end() {
    let fx = Fixture::new().await;
    let model = MockModelServer::start(vec![
        (
            200,
            "OK",
            model_tool_call_reply(
                "call-1",
                "bash",
                r#"{"command":"test -f .git/minion/transcript.json && test -z \"$(git status --porcelain)\" && echo fixed >> file.txt && git add -A && git commit -qm fix"}"#,
            ),
        ),
        (200, "OK", model_text_reply("done")),
    ])
    .await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_mode: "host",
        agent_model: Some("test/model"),
        agent_api_url: Some(model.url.clone()),
        verify_command: strings(&["sh", "-c", "grep -q fixed file.txt"]),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            agent_succeeded: 1,
            ..RunSummary::default()
        }
    );
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::AgentSucceeded);
    assert_ne!(record.head_oid, fx.git.head_oid);
    assert_eq!(record.attempts, 1);
    assert_eq!(record.last_error, None);
    assert_eq!(fx.git.bare_head(), record.head_oid);
    assert!(fx.git.bare_file("file.txt").contains("fixed"));
    assert_eq!(fx.work_dir_entries(), 0, "workspace must be cleaned up");

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "one tool-call turn and one final reply");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/chat/completions");
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer test-model-key")
    );
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["model"], "test/model");
    assert_eq!(body["tools"][0]["function"]["name"], "bash");
    assert_eq!(body["parallel_tool_calls"], false);
}

// A host-mode model failure is retried with feedback and then escalated.
#[tokio::test]
async fn host_agent_model_error_escalates_after_max_attempts() {
    let fx = Fixture::new().await;
    let error_reply = json!({"error": {"code": 400, "message": "bad request"}});
    let model = MockModelServer::start(vec![
        (400, "Bad Request", error_reply.clone()),
        (400, "Bad Request", error_reply),
    ])
    .await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_mode: "host",
        agent_model: Some("test/model"),
        agent_api_url: Some(model.url.clone()),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(summary.escalated, 1, "summary: {summary:?}");
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::Escalated);
    assert_eq!(record.attempts, 2);
    let last_error = record.last_error.unwrap_or_default();
    assert!(last_error.contains("host agent failed"), "{last_error}");
    assert!(last_error.contains("model request failed"), "{last_error}");
    assert!(last_error.contains("Attempt 2 failed"), "{last_error}");
    assert_eq!(model.requests().len(), 2, "one request per attempt");
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
    assert_eq!(fx.work_dir_entries(), 0);
}

// A host-mode attempt over the configured cost cap fails before running its
// tool calls and is retried with feedback, then escalated.
#[tokio::test]
async fn host_agent_cost_limit_escalates_with_cost_error() {
    let fx = Fixture::new().await;
    let mut reply = model_tool_call_reply("call-1", "bash", r#"{"command":"touch ran.txt"}"#);
    reply["usage"]["cost"] = json!(0.05);
    let model = MockModelServer::start(vec![(200, "OK", reply.clone()), (200, "OK", reply)]).await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_mode: "host",
        agent_model: Some("test/model"),
        agent_api_url: Some(model.url.clone()),
        agent_max_cost_usd: Some(0.01),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(summary.escalated, 1, "summary: {summary:?}");
    let record = fx.status_record("owner/repo#7");
    assert_eq!(record.status, PrStatus::Escalated);
    assert_eq!(record.attempts, 2);
    let last_error = record.last_error.unwrap_or_default();
    assert!(last_error.contains("host agent failed"), "{last_error}");
    assert!(last_error.contains("cost limit exceeded"), "{last_error}");
    assert!(last_error.contains("$0.0500 > $0.0100"), "{last_error}");
    assert!(last_error.contains("Attempt 2 failed"), "{last_error}");
    assert_eq!(model.requests().len(), 2, "one request per attempt");
    assert_eq!(fx.git.bare_head(), fx.git.head_oid);
    assert_eq!(fx.work_dir_entries(), 0);
}

/// Writes an executable fake container runtime that logs every call (args
/// joined with `|`, one line per call) to `log`. `run -d` prints a fake
/// container id, `exec` skips `-i`/`-w <dir>`/name and runs the command, and
/// `rm -f` succeeds.
#[cfg(unix)]
fn fake_container_runtime(dir: &Path, log: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-runtime");
    let text = format!(
        r#"#!/bin/sh
log='{}'
line=""
for arg in "$@"; do
  line="$line|$arg"
done
printf '%s\n' "$line" >> "$log"
cmd="$1"
shift
case "$cmd" in
  run)
    echo "fake-container-id"
    ;;
  exec)
    while [ $# -gt 0 ]; do
      case "$1" in
        -i) shift ;;
        -w) shift 2 ;;
        *) break ;;
      esac
    done
    shift
    exec "$@"
    ;;
  rm)
    exit 0
    ;;
esac
exit 0
"#,
        log.display()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn runtime_calls(log: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.trim_start_matches('|')
                .split('|')
                .map(str::to_string)
                .collect()
        })
        .collect()
}

// A container-backend host attempt runs every bash tool call and the
// verification command in one container, then finishes it.
#[cfg(unix)]
#[tokio::test]
async fn host_agent_container_attempt_uses_one_session_for_tools_and_verify() {
    let fx = Fixture::new().await;
    let log = fx.tmp.path().join("runtime.log");
    let script = fake_container_runtime(fx.tmp.path(), &log);
    let model = MockModelServer::start(vec![
        (
            200,
            "OK",
            model_tool_call_reply(
                "call-1",
                "bash",
                r#"{"command":"echo state > .session-marker && echo fixed >> file.txt && git add -A && git commit -qm fix"}"#,
            ),
        ),
        (
            200,
            "OK",
            model_tool_call_reply("call-2", "bash", r#"{"command":"cat .session-marker"}"#),
        ),
        (200, "OK", model_text_reply("done")),
    ])
    .await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_mode: "host",
        agent_model: Some("test/model"),
        agent_api_url: Some(model.url.clone()),
        verify_command: strings(&[
            "sh",
            "-c",
            "grep -q fixed file.txt && grep -q state .session-marker",
        ]),
        sandbox_backend: "container",
        sandbox_runtime: Some(script.display().to_string()),
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(
        summary,
        RunSummary {
            repos: 1,
            prs: 1,
            agent_succeeded: 1,
            ..RunSummary::default()
        }
    );
    let calls = runtime_calls(&log);
    let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
    let execs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "exec").collect();
    let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
    assert_eq!(
        runs.len(),
        1,
        "one container for the whole attempt: {calls:?}"
    );
    assert_eq!(execs.len(), 3, "two tool calls and verify: {calls:?}");
    assert_eq!(
        removes.len(),
        1,
        "container removed after the attempt: {calls:?}"
    );
    let name = runs[0][runs[0].iter().position(|a| a == "--name").unwrap() + 1].clone();
    for exec in &execs {
        assert_eq!(exec[3], name, "every command runs in the same container");
    }
    assert_eq!(removes[0], &strings(&["rm", "-f", &name]));
    assert_eq!(fx.work_dir_entries(), 0, "workspace must be cleaned up");
}

// Each host-mode attempt gets its own container, and every path (including
// an attempt with no new commit) removes it; verify runs in the attempt's
// container.
#[cfg(unix)]
#[tokio::test]
async fn host_agent_container_attempts_each_own_a_container_and_finish_it() {
    let fx = Fixture::new().await;
    let log = fx.tmp.path().join("runtime.log");
    let script = fake_container_runtime(fx.tmp.path(), &log);
    // Both attempts run one tool call but never commit, so both fail on the
    // missing commit and each starts and finishes its own container.
    let model = MockModelServer::start(vec![
        (
            200,
            "OK",
            model_tool_call_reply("call-1", "bash", r#"{"command":"touch ran.txt"}"#),
        ),
        (200, "OK", model_text_reply("done")),
        (
            200,
            "OK",
            model_tool_call_reply("call-2", "bash", r#"{"command":"touch ran.txt"}"#),
        ),
        (200, "OK", model_text_reply("done")),
    ])
    .await;
    fx.mock.set_prs(
        "owner/repo",
        vec![pr_node(
            7,
            BRANCH,
            &fx.git.head_oid,
            "UNSTABLE",
            &[failed_check("test")],
        )],
    );
    let spec = ConfigSpec {
        agent: true,
        agent_mode: "host",
        agent_model: Some("test/model"),
        agent_api_url: Some(model.url.clone()),
        sandbox_backend: "container",
        sandbox_runtime: Some(script.display().to_string()),
        max_attempts: 2,
        ..ConfigSpec::default()
    };
    let mut engine = fx.engine(&spec, false);

    let summary = engine.run_once().await.unwrap();

    assert_eq!(summary.escalated, 1, "summary: {summary:?}");
    let calls = runtime_calls(&log);
    let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
    let execs = calls.iter().filter(|c| c[0] == "exec").count();
    let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
    assert_eq!(runs.len(), 2, "one container per attempt: {calls:?}");
    assert_eq!(execs, 2, "one tool call per attempt: {calls:?}");
    assert_eq!(removes.len(), 2, "both containers removed: {calls:?}");
    let first = runs[0][runs[0].iter().position(|a| a == "--name").unwrap() + 1].clone();
    let second = runs[1][runs[1].iter().position(|a| a == "--name").unwrap() + 1].clone();
    assert_ne!(first, second, "attempt containers must not be reused");
    assert_eq!(removes[0], &strings(&["rm", "-f", &first]));
    assert_eq!(removes[1], &strings(&["rm", "-f", &second]));
    assert_eq!(fx.work_dir_entries(), 0, "workspace must be cleaned up");
}
