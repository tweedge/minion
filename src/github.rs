use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use reqwest::{RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::config::GithubConfig;

const USER_AGENT_VALUE: &str = "minion-maintainer";
const ACCEPT_VALUE: &str = "application/vnd.github+json";
const API_VERSION_HEADER: &str = "X-GitHub-Api-Version";
const API_VERSION_VALUE: &str = "2022-11-28";
const REPO_PAGE_SIZE: usize = 100;

const OPEN_PRS_QUERY: &str = r#"
query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 50, states: OPEN, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number title url isDraft headRefName headRefOid baseRefName isCrossRepository
        mergeable mergeStateStatus changedFiles
        author { login __typename }
        statusCheckRollup {
          state
          contexts(first: 100) {
            nodes {
              __typename
              ... on CheckRun { name status conclusion detailsUrl }
              ... on StatusContext { context state targetUrl }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// "owner/name"
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    /// GraphQL login, e.g. "dependabot" for bot accounts.
    pub author_login: String,
    /// `__typename == "Bot"`.
    pub author_is_bot: bool,
    pub is_draft: bool,
    pub head_ref: String,
    pub head_oid: String,
    pub base_ref: String,
    /// Fork PR: we cannot push to its head branch.
    pub is_cross_repository: bool,
    /// MERGEABLE | CONFLICTING | UNKNOWN
    pub mergeable: Option<String>,
    /// CLEAN | DIRTY | BLOCKED | BEHIND | UNSTABLE | HAS_HOOKS | DRAFT | UNKNOWN
    pub merge_state_status: Option<String>,
    pub changed_files: u32,
    /// Empty when `statusCheckRollup` is null.
    pub checks: Vec<CheckContext>,
    /// `statusCheckRollup.state` when present.
    pub rollup_state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckContext {
    CheckRun {
        name: String,
        status: Option<String>,
        conclusion: Option<String>,
        details_url: Option<String>,
    },
    Status {
        context: String,
        state: String,
        target_url: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub full_name: String,
    pub fork: bool,
    pub archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    pub merged: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct Github {
    client: reqwest::Client,
    api_url: String,
    token: String,
}

impl Github {
    pub fn new(api_url: &str, token: String) -> Result<Github> {
        // reqwest is built with `rustls-no-provider`, so a process-wide crypto
        // provider must exist before any client is constructed, even for plain
        // HTTP. `main` installs ring per the design; installing again is a no-op
        // that keeps `Github::new` usable on its own (tests, direct callers).
        install_rustls_provider();

        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT_VALUE)
            .build()
            .context("failed to build HTTP client")?;
        Ok(Github {
            client,
            api_url: api_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    pub async fn list_open_prs(&self, repo: &str) -> Result<Vec<PullRequest>> {
        let (owner, name) = split_repo(repo)?;
        let mut pull_requests = Vec::new();
        let mut after: Option<String> = None;

        loop {
            let request_body = json!({
                "query": OPEN_PRS_QUERY,
                "variables": {
                    "owner": owner,
                    "name": name,
                    "after": after,
                },
            });
            let response = self
                .apply_headers(
                    self.client
                        .post(format!("{}/graphql", self.api_url))
                        .header(CONTENT_TYPE, "application/json"),
                )
                .json(&request_body)
                .send()
                .await
                .with_context(|| format!("GraphQL request for {repo} failed"))?;

            let status = response.status();
            let body = response
                .text()
                .await
                .with_context(|| format!("failed to read GraphQL response for {repo}"))?;

            let payload: GraphQlResponse = match serde_json::from_str(&body) {
                Ok(payload) => payload,
                Err(_) if !status.is_success() => {
                    bail!(
                        "GraphQL request for {repo} failed with HTTP {status}: {}",
                        body.trim()
                    );
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to decode GraphQL response for {repo}"));
                }
            };

            if let Some(errors) = payload.errors.filter(|errors| !errors.is_empty()) {
                let messages: Vec<String> = errors
                    .into_iter()
                    .map(|error| {
                        error
                            .message
                            .unwrap_or_else(|| "unknown GraphQL error".to_string())
                    })
                    .collect();
                bail!("GraphQL errors for {repo}: {}", messages.join("; "));
            }

            if !status.is_success() {
                bail!(
                    "GraphQL request for {repo} failed with HTTP {status}: {}",
                    body.trim()
                );
            }

            let repository = payload
                .data
                .and_then(|data| data.repository)
                .with_context(|| format!("GraphQL response for {repo} has no repository data"))?;

            for node in repository.pull_requests.nodes.into_iter().flatten() {
                pull_requests.push(parse_pull_request(repo, node));
            }

            let page_info = repository.pull_requests.page_info;
            if !page_info.has_next_page {
                break;
            }
            match page_info.end_cursor {
                Some(cursor) if !cursor.is_empty() => after = Some(cursor),
                _ => {
                    bail!(
                        "GraphQL pagination for {repo} reported another page without an endCursor"
                    );
                }
            }
        }

        Ok(pull_requests)
    }

    pub async fn list_owner_repositories(&self, owner: &str) -> Result<Vec<RepoInfo>> {
        let user: RestUser = self
            .get_json(
                &format!("{}/users/{owner}", self.api_url),
                "user lookup",
                owner,
            )
            .await?;

        let (endpoint, list_type, kind) = if user.kind == "Organization" {
            ("orgs", "all", "org")
        } else {
            ("users", "owner", "user")
        };
        let base = format!("{}/{endpoint}/{owner}/repos", self.api_url);

        let mut repos = Vec::new();
        let mut page = 1usize;
        loop {
            let url = format!("{base}?per_page={REPO_PAGE_SIZE}&type={list_type}&page={page}");
            let subject = format!("{kind} {owner}");
            let entries: Vec<RestRepo> = self.get_json(&url, "repository list", &subject).await?;
            let count = entries.len();
            repos.extend(entries.into_iter().map(|entry| RepoInfo {
                full_name: entry.full_name,
                fork: entry.fork,
                archived: entry.archived,
            }));
            if count < REPO_PAGE_SIZE {
                break;
            }
            page += 1;
        }

        Ok(repos)
    }

    pub async fn resolve_repositories(&self, cfg: &GithubConfig) -> Result<Vec<String>> {
        let mut names: BTreeSet<String> = cfg.repositories.iter().cloned().collect();

        for owner in &cfg.owners {
            let repos = self
                .list_owner_repositories(owner)
                .await
                .with_context(|| format!("failed to list repositories for owner {owner}"))?;
            for repo in repos {
                if repo.archived || (repo.fork && !cfg.include_forks) {
                    continue;
                }
                names.insert(repo.full_name);
            }
        }

        let excluded: BTreeSet<String> = cfg
            .exclude_repositories
            .iter()
            .map(|repo| repo.to_ascii_lowercase())
            .collect();
        let resolved = names
            .into_iter()
            .filter(|repo| !excluded.contains(&repo.to_ascii_lowercase()))
            .collect();

        Ok(resolved)
    }

    pub async fn merge_pull_request(
        &self,
        repo: &str,
        number: u64,
        sha: &str,
        method: &str,
    ) -> Result<MergeOutcome> {
        let url = format!("{}/repos/{repo}/pulls/{number}/merge", self.api_url);
        let response = self
            .apply_headers(
                self.client
                    .put(url)
                    .header(CONTENT_TYPE, "application/json"),
            )
            .json(&json!({
                "sha": sha,
                "merge_method": method,
            }))
            .send()
            .await
            .with_context(|| format!("merge request for {repo}#{number} failed"))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("failed to read merge response for {repo}#{number}"))?;
        let parsed: Option<MergeResponse> = serde_json::from_str(&body).ok();

        if status == StatusCode::OK {
            let Some(parsed) = parsed else {
                bail!(
                    "failed to decode merge response for {repo}#{number}: {}",
                    body.trim()
                );
            };
            if parsed.merged.unwrap_or(false) {
                return Ok(MergeOutcome {
                    merged: true,
                    message: parsed.message.unwrap_or_default(),
                });
            }
            let message = parsed
                .message
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| status_text(status, &body));
            return Ok(MergeOutcome {
                merged: false,
                message,
            });
        }

        let message = parsed
            .and_then(|parsed| parsed.message)
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| status_text(status, &body));
        Ok(MergeOutcome {
            merged: false,
            message,
        })
    }

    fn apply_headers(&self, builder: RequestBuilder) -> RequestBuilder {
        let builder = builder
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(ACCEPT, ACCEPT_VALUE)
            .header(API_VERSION_HEADER, API_VERSION_VALUE);
        if self.token.is_empty() {
            builder
        } else {
            builder.bearer_auth(&self.token)
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        what: &str,
        subject: &str,
    ) -> Result<T> {
        let response = self
            .apply_headers(self.client.get(url))
            .send()
            .await
            .with_context(|| format!("{what} request for {subject} failed"))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("failed to read {what} response for {subject}"))?;

        if !status.is_success() {
            bail!(
                "{what} request for {subject} failed with HTTP {status}: {}",
                body.trim()
            );
        }

        serde_json::from_str(&body)
            .with_context(|| format!("failed to decode {what} response for {subject}"))
    }
}

#[allow(deprecated)]
fn install_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[derive(Debug, Deserialize)]
struct GraphQlResponse {
    #[serde(default)]
    data: Option<GraphQlData>,
    #[serde(default)]
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphQlData {
    #[serde(default)]
    repository: Option<GraphQlRepository>,
}

#[derive(Debug, Deserialize)]
struct GraphQlRepository {
    #[serde(rename = "pullRequests")]
    pull_requests: PullRequestConnection,
}

#[derive(Debug, Deserialize, Default)]
struct PullRequestConnection {
    #[serde(rename = "pageInfo", default)]
    page_info: PageInfo,
    #[serde(default)]
    nodes: Vec<Option<PullRequestNode>>,
}

#[derive(Debug, Deserialize, Default)]
struct PageInfo {
    #[serde(rename = "hasNextPage", default)]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PullRequestNode {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "isDraft", default)]
    is_draft: bool,
    #[serde(rename = "headRefName", default)]
    head_ref: String,
    #[serde(rename = "headRefOid", default)]
    head_oid: String,
    #[serde(rename = "baseRefName", default)]
    base_ref: String,
    #[serde(rename = "isCrossRepository", default)]
    is_cross_repository: bool,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(rename = "mergeStateStatus", default)]
    merge_state_status: Option<String>,
    #[serde(rename = "changedFiles", default)]
    changed_files: u32,
    #[serde(default)]
    author: Option<AuthorNode>,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<StatusCheckRollup>,
}

#[derive(Debug, Deserialize)]
struct AuthorNode {
    #[serde(default)]
    login: String,
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatusCheckRollup {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    contexts: Option<CheckContexts>,
}

#[derive(Debug, Deserialize, Default)]
struct CheckContexts {
    #[serde(default)]
    nodes: Vec<Option<CheckContextNode>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum CheckContextNode {
    CheckRun {
        #[serde(default)]
        name: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        conclusion: Option<String>,
        #[serde(rename = "detailsUrl", default)]
        details_url: Option<String>,
    },
    StatusContext {
        #[serde(default)]
        context: String,
        #[serde(default)]
        state: String,
        #[serde(rename = "targetUrl", default)]
        target_url: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

fn parse_pull_request(repo: &str, node: PullRequestNode) -> PullRequest {
    let (author_login, author_is_bot) = match node.author {
        Some(author) => (author.login, author.typename.as_deref() == Some("Bot")),
        None => (String::new(), false),
    };

    let (checks, rollup_state) = match node.status_check_rollup {
        Some(rollup) => {
            let checks = rollup
                .contexts
                .map(|contexts| contexts.nodes)
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .filter_map(parse_check_context)
                .collect();
            (checks, rollup.state)
        }
        None => (Vec::new(), None),
    };

    PullRequest {
        repo: repo.to_string(),
        number: node.number,
        title: node.title,
        url: node.url,
        author_login,
        author_is_bot,
        is_draft: node.is_draft,
        head_ref: node.head_ref,
        head_oid: node.head_oid,
        base_ref: node.base_ref,
        is_cross_repository: node.is_cross_repository,
        mergeable: node.mergeable,
        merge_state_status: node.merge_state_status,
        changed_files: node.changed_files,
        checks,
        rollup_state,
    }
}

fn parse_check_context(node: CheckContextNode) -> Option<CheckContext> {
    match node {
        CheckContextNode::CheckRun {
            name,
            status,
            conclusion,
            details_url,
        } => Some(CheckContext::CheckRun {
            name,
            status,
            conclusion,
            details_url,
        }),
        CheckContextNode::StatusContext {
            context,
            state,
            target_url,
        } => Some(CheckContext::Status {
            context,
            state,
            target_url,
        }),
        CheckContextNode::Unknown => None,
    }
}

#[derive(Debug, Deserialize)]
struct RestUser {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Deserialize)]
struct RestRepo {
    full_name: String,
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    archived: bool,
}

#[derive(Debug, Deserialize)]
struct MergeResponse {
    #[serde(default)]
    merged: Option<bool>,
    #[serde(default)]
    message: Option<String>,
}

fn split_repo(repo: &str) -> Result<(&str, &str)> {
    let mut parts = repo.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty() => {
            Ok((owner, name))
        }
        _ => bail!("repository {repo:?} must be in \"owner/name\" form"),
    }
}

fn status_text(status: StatusCode, body: &str) -> String {
    let reason = status.canonical_reason().unwrap_or("error");
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("HTTP {} {reason}", status.as_u16())
    } else {
        format!("HTTP {} {reason}: {trimmed}", status.as_u16())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::net::tcp::OwnedReadHalf;

    use super::*;

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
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

    struct MockServer {
        url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    impl MockServer {
        async fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let pending = Arc::new(Mutex::new(VecDeque::from(responses)));

            let recorded = Arc::clone(&requests);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let recorded = Arc::clone(&recorded);
                    let pending = Arc::clone(&pending);
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        let Some(request) = read_request(&mut reader).await else {
                            return;
                        };
                        recorded.lock().unwrap().push(request);

                        let response = pending.lock().unwrap().pop_front().unwrap_or_else(|| {
                            MockResponse::with_status(500, "Internal Server Error", "{}")
                        });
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
                requests,
            }
        }

        fn url(&self) -> &str {
            &self.url
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    async fn read_request(reader: &mut BufReader<OwnedReadHalf>) -> Option<RecordedRequest> {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await.ok()? == 0 {
            return None;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();

        let mut headers = HashMap::new();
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

    fn github(mock: &MockServer) -> Github {
        Github::new(mock.url(), "test-token".to_string()).unwrap()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn assert_common_headers(request: &RecordedRequest, token: &str) {
        let expected_auth = format!("Bearer {token}");
        assert_eq!(
            request.headers.get("authorization"),
            Some(&expected_auth),
            "authorization header"
        );
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some("minion-maintainer")
        );
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("application/vnd.github+json")
        );
        assert_eq!(
            request
                .headers
                .get("x-github-api-version")
                .map(String::as_str),
            Some("2022-11-28")
        );
    }

    fn tweedge_repos() -> Value {
        json!([
            {"full_name": "tweedge/goodbar", "fork": false, "archived": false},
            {"full_name": "tweedge/ExcludedRepo", "fork": false, "archived": false},
            {"full_name": "tweedge/archived-repo", "fork": false, "archived": true},
            {"full_name": "tweedge/fork-repo", "fork": true, "archived": false},
            {"full_name": "tweedge/another", "fork": false, "archived": false},
            {"full_name": "tweedge/fork-archived", "fork": true, "archived": true}
        ])
    }

    #[tokio::test]
    async fn lists_open_prs_with_checks_bot_author_and_pagination() {
        let page_one = json!({
            "data": {
                "repository": {
                    "pullRequests": {
                        "pageInfo": { "hasNextPage": true, "endCursor": "cursor-page-2" },
                        "nodes": [
                            {
                                "number": 12,
                                "title": "Bump foo from 1.0.0 to 2.0.0",
                                "url": "https://github.com/tweedge/goodbar/pull/12",
                                "isDraft": false,
                                "headRefName": "dependabot/cargo/foo-2.0.0",
                                "headRefOid": "abc123def456",
                                "baseRefName": "main",
                                "isCrossRepository": false,
                                "mergeable": "MERGEABLE",
                                "mergeStateStatus": "CLEAN",
                                "changedFiles": 4,
                                "author": { "login": "dependabot", "__typename": "Bot" },
                                "statusCheckRollup": {
                                    "state": "SUCCESS",
                                    "contexts": {
                                        "nodes": [
                                            {
                                                "__typename": "CheckRun",
                                                "name": "build",
                                                "status": "COMPLETED",
                                                "conclusion": "SUCCESS",
                                                "detailsUrl": "https://github.com/tweedge/goodbar/runs/1"
                                            },
                                            {
                                                "__typename": "StatusContext",
                                                "context": "ci/lint",
                                                "state": "SUCCESS",
                                                "targetUrl": "https://ci.example/status/2"
                                            },
                                            {
                                                "__typename": "SomeFutureContext",
                                                "name": "ignored"
                                            }
                                        ]
                                    }
                                }
                            },
                            {
                                "number": 13,
                                "title": "Work in progress",
                                "url": "https://github.com/tweedge/goodbar/pull/13",
                                "isDraft": true,
                                "headRefName": "feature/wip",
                                "headRefOid": "000111222333",
                                "baseRefName": "develop",
                                "isCrossRepository": true,
                                "mergeable": null,
                                "mergeStateStatus": null,
                                "changedFiles": 0,
                                "author": { "login": "tweedge", "__typename": "User" },
                                "statusCheckRollup": null
                            }
                        ]
                    }
                }
            }
        });
        let page_two = json!({
            "data": {
                "repository": {
                    "pullRequests": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [
                            {
                                "number": 14,
                                "title": "Orphaned PR",
                                "url": "https://github.com/tweedge/goodbar/pull/14",
                                "isDraft": false,
                                "headRefName": "orphan",
                                "headRefOid": "deadbeef",
                                "baseRefName": "main",
                                "isCrossRepository": false,
                                "mergeable": "CONFLICTING",
                                "mergeStateStatus": "DIRTY",
                                "changedFiles": 1,
                                "author": null,
                                "statusCheckRollup": {
                                    "state": "FAILURE",
                                    "contexts": {
                                        "nodes": [
                                            {
                                                "__typename": "CheckRun",
                                                "name": "test",
                                                "status": "COMPLETED",
                                                "conclusion": "FAILURE",
                                                "detailsUrl": null
                                            }
                                        ]
                                    }
                                }
                            }
                        ]
                    }
                }
            }
        });
        let mock = MockServer::start(vec![
            MockResponse::ok(page_one.to_string()),
            MockResponse::ok(page_two.to_string()),
        ])
        .await;
        // The trailing slash on the base URL must be trimmed.
        let gh = Github::new(&format!("{}/", mock.url()), "test-token".to_string()).unwrap();

        let prs = gh.list_open_prs("tweedge/goodbar").await.unwrap();
        assert_eq!(prs.len(), 3);

        let first = &prs[0];
        assert_eq!(first.repo, "tweedge/goodbar");
        assert_eq!(first.number, 12);
        assert_eq!(first.title, "Bump foo from 1.0.0 to 2.0.0");
        assert_eq!(first.url, "https://github.com/tweedge/goodbar/pull/12");
        assert_eq!(first.author_login, "dependabot");
        assert!(first.author_is_bot);
        assert!(!first.is_draft);
        assert_eq!(first.head_ref, "dependabot/cargo/foo-2.0.0");
        assert_eq!(first.head_oid, "abc123def456");
        assert_eq!(first.base_ref, "main");
        assert!(!first.is_cross_repository);
        assert_eq!(first.mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(first.merge_state_status.as_deref(), Some("CLEAN"));
        assert_eq!(first.changed_files, 4);
        assert_eq!(first.rollup_state.as_deref(), Some("SUCCESS"));
        assert_eq!(
            first.checks,
            vec![
                CheckContext::CheckRun {
                    name: "build".to_string(),
                    status: Some("COMPLETED".to_string()),
                    conclusion: Some("SUCCESS".to_string()),
                    details_url: Some("https://github.com/tweedge/goodbar/runs/1".to_string()),
                },
                CheckContext::Status {
                    context: "ci/lint".to_string(),
                    state: "SUCCESS".to_string(),
                    target_url: Some("https://ci.example/status/2".to_string()),
                },
            ]
        );

        let second = &prs[1];
        assert_eq!(second.repo, "tweedge/goodbar");
        assert_eq!(second.number, 13);
        assert_eq!(second.author_login, "tweedge");
        assert!(!second.author_is_bot);
        assert!(second.is_draft);
        assert_eq!(second.base_ref, "develop");
        assert!(second.is_cross_repository);
        assert_eq!(second.mergeable, None);
        assert_eq!(second.merge_state_status, None);
        assert_eq!(second.rollup_state, None);
        assert!(second.checks.is_empty());

        let third = &prs[2];
        assert_eq!(third.number, 14);
        assert_eq!(third.repo, "tweedge/goodbar");
        assert_eq!(third.author_login, "");
        assert!(!third.author_is_bot);
        assert_eq!(third.rollup_state.as_deref(), Some("FAILURE"));
        assert_eq!(
            third.checks,
            vec![CheckContext::CheckRun {
                name: "test".to_string(),
                status: Some("COMPLETED".to_string()),
                conclusion: Some("FAILURE".to_string()),
                details_url: None,
            }]
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/graphql");
            assert_common_headers(request, "test-token");
            assert_eq!(
                request.headers.get("content-type").map(String::as_str),
                Some("application/json")
            );
        }

        let first_body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(first_body["variables"]["owner"], "tweedge");
        assert_eq!(first_body["variables"]["name"], "goodbar");
        assert!(first_body["variables"]["after"].is_null());
        let query = first_body["query"].as_str().unwrap();
        assert!(query.contains("pullRequests(first: 50, states: OPEN, after: $after)"));
        assert!(query.contains("contexts(first: 100)"));
        assert!(query.contains("... on CheckRun"));
        assert!(query.contains("... on StatusContext"));

        let second_body: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(second_body["variables"]["after"], "cursor-page-2");
    }

    #[tokio::test]
    async fn graphql_errors_array_on_http_200_is_an_error() {
        let mock = MockServer::start(vec![MockResponse::ok(
            json!({
                "errors": [{"message": "Could not resolve to a Repository"}],
                "data": null
            })
            .to_string(),
        )])
        .await;
        let gh = github(&mock);

        let err = gh.list_open_prs("tweedge/missing").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("Could not resolve to a Repository"),
            "{message}"
        );
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn graphql_http_401_is_an_error() {
        let mock = MockServer::start(vec![MockResponse::with_status(
            401,
            "Unauthorized",
            json!({"message": "Bad credentials"}).to_string(),
        )])
        .await;
        let gh = github(&mock);

        let err = gh.list_open_prs("tweedge/goodbar").await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("401"), "{message}");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_common_headers(&requests[0], "test-token");
    }

    #[tokio::test]
    async fn merge_success_sends_sha_and_method() {
        let mock = MockServer::start(vec![MockResponse::ok(
            json!({
                "sha": "abc123",
                "merged": true,
                "message": "Pull Request successfully merged"
            })
            .to_string(),
        )])
        .await;
        let gh = github(&mock);

        let outcome = gh
            .merge_pull_request("tweedge/goodbar", 12, "abc123", "squash")
            .await
            .unwrap();
        assert!(outcome.merged);
        assert_eq!(outcome.message, "Pull Request successfully merged");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/repos/tweedge/goodbar/pulls/12/merge");
        assert_common_headers(request, "test-token");
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body, json!({"sha": "abc123", "merge_method": "squash"}));
    }

    #[tokio::test]
    async fn merge_refusal_returns_message_and_status_text_fallback() {
        let mock = MockServer::start(vec![
            MockResponse::with_status(
                405,
                "Method Not Allowed",
                json!({
                    "message": "Pull Request is not mergeable",
                    "documentation_url": "https://docs.github.com/rest"
                })
                .to_string(),
            ),
            MockResponse::ok(
                json!({"merged": false, "message": "Head branch was modified"}).to_string(),
            ),
            MockResponse::with_status(404, "Not Found", "not json"),
        ])
        .await;
        let gh = github(&mock);

        let refused = gh
            .merge_pull_request("tweedge/goodbar", 12, "abc123", "squash")
            .await
            .unwrap();
        assert!(!refused.merged);
        assert_eq!(refused.message, "Pull Request is not mergeable");

        let refused_200 = gh
            .merge_pull_request("tweedge/goodbar", 12, "abc123", "squash")
            .await
            .unwrap();
        assert!(!refused_200.merged);
        assert_eq!(refused_200.message, "Head branch was modified");

        let fallback = gh
            .merge_pull_request("tweedge/goodbar", 12, "abc123", "squash")
            .await
            .unwrap();
        assert!(!fallback.merged);
        assert!(fallback.message.contains("404"), "{}", fallback.message);
        assert!(
            fallback.message.contains("Not Found"),
            "{}",
            fallback.message
        );
        assert_eq!(mock.requests().len(), 3);
    }

    #[tokio::test]
    async fn merge_success_with_invalid_json_is_an_error() {
        let mock = MockServer::start(vec![MockResponse::ok("not json")]).await;
        let gh = github(&mock);
        let err = gh
            .merge_pull_request("tweedge/goodbar", 12, "abc123", "squash")
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("failed to decode"), "{message}");
    }

    #[tokio::test]
    async fn resolve_repositories_for_user_filters_and_excludes() {
        let mock = MockServer::start(vec![
            MockResponse::ok(json!({"login": "tweedge", "type": "User"}).to_string()),
            MockResponse::ok(tweedge_repos().to_string()),
        ])
        .await;
        let gh = github(&mock);
        let cfg = GithubConfig {
            owners: strings(&["tweedge"]),
            repositories: strings(&["tweedge/goodbar", "other/explicit", "other/explicit"]),
            exclude_repositories: strings(&["TWEEDGE/excludedrepo"]),
            ..Default::default()
        };

        let resolved = gh.resolve_repositories(&cfg).await.unwrap();
        assert_eq!(
            resolved,
            strings(&["other/explicit", "tweedge/another", "tweedge/goodbar"])
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/users/tweedge");
        assert_eq!(requests[1].method, "GET");
        assert_eq!(
            requests[1].path,
            "/users/tweedge/repos?per_page=100&type=owner&page=1"
        );
        assert_common_headers(&requests[0], "test-token");
        assert_common_headers(&requests[1], "test-token");
    }

    #[tokio::test]
    async fn resolve_repositories_include_forks_keeps_non_archived_forks() {
        let mock = MockServer::start(vec![
            MockResponse::ok(json!({"login": "tweedge", "type": "User"}).to_string()),
            MockResponse::ok(tweedge_repos().to_string()),
        ])
        .await;
        let gh = github(&mock);
        let cfg = GithubConfig {
            owners: strings(&["tweedge"]),
            exclude_repositories: strings(&["tweedge/EXCLUDEDREPO"]),
            include_forks: true,
            ..Default::default()
        };

        let resolved = gh.resolve_repositories(&cfg).await.unwrap();
        assert_eq!(
            resolved,
            strings(&["tweedge/another", "tweedge/fork-repo", "tweedge/goodbar"])
        );
    }

    #[tokio::test]
    async fn resolve_repositories_uses_org_endpoint() {
        let mock = MockServer::start(vec![
            MockResponse::ok(json!({"login": "acme", "type": "Organization"}).to_string()),
            MockResponse::ok(
                json!([
                    {"full_name": "acme/tools", "fork": false, "archived": false},
                    {"full_name": "acme/old", "fork": false, "archived": true}
                ])
                .to_string(),
            ),
        ])
        .await;
        let gh = github(&mock);
        let cfg = GithubConfig {
            owners: strings(&["acme"]),
            ..Default::default()
        };

        let resolved = gh.resolve_repositories(&cfg).await.unwrap();
        assert_eq!(resolved, strings(&["acme/tools"]));

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/users/acme");
        assert_eq!(
            requests[1].path,
            "/orgs/acme/repos?per_page=100&type=all&page=1"
        );
        assert_common_headers(&requests[0], "test-token");
        assert_common_headers(&requests[1], "test-token");
    }

    #[tokio::test]
    async fn list_owner_repositories_paginates() {
        let first_page: Vec<Value> = (0..100)
            .map(|index| {
                json!({
                    "full_name": format!("many/repo-{index:03}"),
                    "fork": false,
                    "archived": false
                })
            })
            .collect();
        let second_page = json!([
            {"full_name": "many/extra", "fork": true, "archived": false}
        ]);
        let mock = MockServer::start(vec![
            MockResponse::ok(json!({"type": "User"}).to_string()),
            MockResponse::ok(Value::Array(first_page).to_string()),
            MockResponse::ok(second_page.to_string()),
        ])
        .await;
        let gh = github(&mock);

        let repos = gh.list_owner_repositories("many").await.unwrap();
        assert_eq!(repos.len(), 101);
        assert_eq!(repos[0].full_name, "many/repo-000");
        assert_eq!(repos[99].full_name, "many/repo-099");
        assert_eq!(
            repos[100],
            RepoInfo {
                full_name: "many/extra".to_string(),
                fork: true,
                archived: false,
            }
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].path, "/users/many");
        assert_eq!(
            requests[1].path,
            "/users/many/repos?per_page=100&type=owner&page=1"
        );
        assert_eq!(
            requests[2].path,
            "/users/many/repos?per_page=100&type=owner&page=2"
        );
        for request in &requests {
            assert_common_headers(request, "test-token");
        }
    }

    #[tokio::test]
    async fn resolve_repositories_error_names_owner() {
        let mock = MockServer::start(vec![MockResponse::with_status(
            404,
            "Not Found",
            json!({"message": "Not Found"}).to_string(),
        )])
        .await;
        let gh = github(&mock);
        let cfg = GithubConfig {
            owners: strings(&["ghost"]),
            ..Default::default()
        };

        let err = gh.resolve_repositories(&cfg).await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("ghost"), "{message}");
        assert!(message.contains("404"), "{message}");
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn resolve_repositories_explicit_only_skips_http() {
        let mock = MockServer::start(vec![]).await;
        let gh = github(&mock);
        let cfg = GithubConfig {
            repositories: strings(&["z/repo", "a/repo", "a/repo"]),
            exclude_repositories: strings(&["Z/REPO"]),
            ..Default::default()
        };

        let resolved = gh.resolve_repositories(&cfg).await.unwrap();
        assert_eq!(resolved, strings(&["a/repo"]));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn empty_token_omits_authorization_header() {
        let mock = MockServer::start(vec![
            MockResponse::ok(json!({"type": "User"}).to_string()),
            MockResponse::ok("[]".to_string()),
        ])
        .await;
        let gh = Github::new(mock.url(), String::new()).unwrap();

        let repos = gh.list_owner_repositories("nobody").await.unwrap();
        assert!(repos.is_empty());

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert!(!request.headers.contains_key("authorization"));
            assert_eq!(
                request.headers.get("user-agent").map(String::as_str),
                Some("minion-maintainer")
            );
            assert_eq!(
                request.headers.get("accept").map(String::as_str),
                Some("application/vnd.github+json")
            );
            assert_eq!(
                request
                    .headers
                    .get("x-github-api-version")
                    .map(String::as_str),
                Some("2022-11-28")
            );
        }
    }
}
