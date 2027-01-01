use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use tokio::process::Command;

const CLONE_DEPTH: &str = "50";
const GIT_USER_NAME: &str = "minion-maintainer";
const GIT_USER_EMAIL: &str = "minion-maintainer@users.noreply.github.com";
const MAX_DIR_ATTEMPTS: u32 = 100;

/// A throwaway clone of a pull request head branch.
#[derive(Debug, Clone)]
pub struct Workspace {
    path: PathBuf,
    original_head: String,
    branch: String,
    git_base_url: String,
}

/// Everything needed to clone one pull request head branch.
#[derive(Debug, Clone, Copy)]
pub struct CloneOptions<'a> {
    pub work_root: &'a Path,
    /// Usually `"owner/repo#123"`; sanitized into the directory name.
    pub key: &'a str,
    pub git_base_url: &'a str,
    pub repo: &'a str,
    pub head_ref: &'a str,
    pub head_oid: &'a str,
    pub token: &'a str,
}

struct GitOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl GitOutput {
    fn describe_failure(&self) -> String {
        let stderr = self.stderr.trim();
        let stdout = self.stdout.trim();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "no output"
        };
        format!("exit code {:?}: {detail}", self.exit_code)
    }
}

/// Clones `opts.head_ref` into a fresh directory under `opts.work_root` and
/// verifies that the clone is at `opts.head_oid`.
pub async fn clone_pr(opts: &CloneOptions<'_>) -> Result<Workspace> {
    std::fs::create_dir_all(opts.work_root)
        .with_context(|| format!("failed to create work root {}", opts.work_root.display()))?;
    let dir = create_unique_dir(opts.work_root, opts.key)?;
    let url = format!(
        "{}/{}.git",
        opts.git_base_url.trim_end_matches('/'),
        opts.repo
    );

    let clone_args: Vec<OsString> = vec![
        "clone".into(),
        "--depth".into(),
        CLONE_DEPTH.into(),
        "--branch".into(),
        opts.head_ref.into(),
        "--single-branch".into(),
        url.clone().into(),
        dir.as_os_str().to_os_string(),
    ];
    // Run from the process's own directory: `dir` is `work_root` joined with
    // the new name, and `work_root` may itself be relative to that directory.
    let clone_out = match run_git(Path::new("."), clone_args, Some((&url, opts.token))).await {
        Ok(out) => out,
        Err(err) => {
            remove_workspace_dir(&dir);
            return Err(err.context("failed to clone pull request branch"));
        }
    };
    if !clone_out.success {
        remove_workspace_dir(&dir);
        bail!("git clone {url} failed ({})", clone_out.describe_failure());
    }

    let head = match rev_parse_head(&dir).await {
        Ok(head) => head,
        Err(err) => {
            remove_workspace_dir(&dir);
            return Err(err.context("failed to inspect cloned head"));
        }
    };
    if head != opts.head_oid.trim() {
        remove_workspace_dir(&dir);
        bail!(
            "remote head changed: expected {}, cloned {}",
            opts.head_oid.trim(),
            head
        );
    }

    for (key, value) in [("user.name", GIT_USER_NAME), ("user.email", GIT_USER_EMAIL)] {
        match run_git(&dir, ["config", key, value], None).await {
            Ok(out) if out.success => {}
            Ok(out) => {
                remove_workspace_dir(&dir);
                bail!("git config {key} failed ({})", out.describe_failure());
            }
            Err(err) => {
                remove_workspace_dir(&dir);
                return Err(err.context(format!("failed to set git config {key}")));
            }
        }
    }

    Ok(Workspace {
        path: dir,
        original_head: head,
        branch: opts.head_ref.to_string(),
        git_base_url: opts.git_base_url.to_string(),
    })
}

impl Workspace {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn original_head(&self) -> &str {
        &self.original_head
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Returns the new head when the agent committed on top of the original
    /// head, `None` when HEAD is unchanged, and an error when history was
    /// rewritten.
    pub async fn new_head(&self) -> Result<Option<String>> {
        let head = rev_parse_head(&self.path)
            .await
            .context("failed to read workspace HEAD")?;
        if head == self.original_head {
            return Ok(None);
        }

        let out = run_git(
            &self.path,
            ["merge-base", "--is-ancestor", &self.original_head, &head],
            None,
        )
        .await
        .context("failed to check whether history was rewritten")?;
        match out.exit_code {
            Some(0) => Ok(Some(head)),
            Some(1) => bail!(
                "history was rewritten: {} is not an ancestor of {}",
                self.original_head,
                head
            ),
            _ => bail!(
                "git merge-base --is-ancestor failed ({})",
                out.describe_failure()
            ),
        }
    }

    /// Pushes the current HEAD to the pull request head branch on `origin`.
    /// Never forces.
    pub async fn push(&self, token: &str) -> Result<()> {
        let refspec = format!("HEAD:refs/heads/{}", self.branch);
        let out = run_git(
            &self.path,
            ["push", "--no-verify", "origin", &refspec],
            Some((&self.git_base_url, token)),
        )
        .await
        .with_context(|| format!("failed to push to origin/{}", self.branch))?;
        if !out.success {
            bail!(
                "git push to origin/{} failed ({})",
                self.branch,
                out.describe_failure()
            );
        }
        Ok(())
    }
}

/// Removes the workspace directory. Best effort and silent.
pub fn cleanup(workspace: Workspace) {
    remove_workspace_dir(&workspace.path);
}

/// Removes a workspace directory, ignoring a missing directory. Best effort and
/// silent; used for cleanup and for failed clones.
pub fn remove_workspace_dir(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

async fn rev_parse_head(repo: &Path) -> Result<String> {
    let out = run_git(repo, ["rev-parse", "HEAD"], None).await?;
    if !out.success {
        bail!("git rev-parse HEAD failed ({})", out.describe_failure());
    }
    Ok(out.stdout.trim().to_string())
}

/// Runs git in `cwd` with stdin closed and prompts disabled, capturing output.
/// When `auth` is `Some((url, token))` and `url` is https with a non-empty
/// token, an Authorization header is passed through git's environment-derived
/// config so the token never appears in argv.
async fn run_git<I, S>(cwd: &Path, args: I, auth: Option<(&str, &str)>) -> Result<GitOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|arg| {
            let arg: &OsStr = arg.as_ref();
            arg.to_os_string()
        })
        .collect();
    let display = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");

    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some((url, token)) = auth {
        apply_https_auth(&mut cmd, url, token);
    }

    let output = cmd
        .output()
        .await
        .with_context(|| format!("failed to run git {display}"))?;
    Ok(GitOutput {
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// GitHub's git HTTPS endpoint accepts the token only as HTTP Basic auth
/// (`x-access-token:<token>`), not as a Bearer token.
fn apply_https_auth(cmd: &mut Command, url: &str, token: &str) {
    if url.starts_with("https://") && !token.is_empty() {
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraheader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {credentials}"),
            );
    }
}

fn create_unique_dir(work_root: &Path, key: &str) -> Result<PathBuf> {
    let base = dir_name_base(key);
    for attempt in 0..MAX_DIR_ATTEMPTS {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let dir = work_root.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create workspace directory {}", dir.display())
                });
            }
        }
    }
    bail!(
        "failed to create a unique workspace directory under {}",
        work_root.display()
    );
}

/// `{sanitized key}-{unix seconds}-{pid}`; anything outside `[A-Za-z0-9._-]`
/// becomes `-`.
fn dir_name_base(key: &str) -> String {
    let mut sanitized = String::with_capacity(key.len());
    for ch in key.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            sanitized.push(ch);
        } else {
            sanitized.push('-');
        }
    }
    if sanitized.is_empty() {
        sanitized.push_str("workspace");
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format!("{sanitized}-{secs}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Output;
    use tempfile::TempDir;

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
        tmp: TempDir,
        bare: PathBuf,
        seed: PathBuf,
        branch: String,
        head_oid: String,
    }

    impl Fixture {
        fn new() -> Fixture {
            let tmp = tempfile::tempdir().unwrap();
            let bare = tmp.path().join("owner").join("repo.git");
            std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
            git_ok(
                tmp.path(),
                &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
            );
            let seed = tmp.path().join("seed");
            git_ok(tmp.path(), &["init", "-b", "main", seed.to_str().unwrap()]);
            commit_file(&seed, "file.txt", "base\n", "initial");
            let branch = "dependabot/foo".to_string();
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
            Fixture {
                tmp,
                bare,
                seed,
                branch,
                head_oid,
            }
        }

        fn work_root(&self) -> PathBuf {
            self.tmp.path().join("work")
        }

        fn base_url(&self) -> String {
            format!("file://{}", self.tmp.path().display())
        }

        fn bare_ref(&self, name: &str) -> String {
            git_ok(
                self.tmp.path(),
                &[
                    "--git-dir",
                    self.bare.to_str().unwrap(),
                    "rev-parse",
                    &format!("refs/heads/{name}"),
                ],
            )
        }
    }

    fn dir_entries(dir: &Path) -> Vec<PathBuf> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
            Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("failed to read {}: {err}", dir.display()),
        }
    }

    #[tokio::test]
    async fn clone_checks_out_head_and_sets_git_identity() {
        let fx = Fixture::new();
        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let ws = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: &fx.branch,
            head_oid: &fx.head_oid,
            token: "",
        })
        .await
        .unwrap();

        assert!(ws.path().is_dir());
        assert_eq!(ws.path().parent(), Some(work_root.as_path()));
        let dir_name = ws
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            dir_name.starts_with("owner-repo-123-"),
            "unexpected dir name {dir_name}"
        );
        assert_eq!(ws.original_head(), fx.head_oid);
        assert_eq!(ws.branch(), "dependabot/foo");
        assert_eq!(git_ok(ws.path(), &["rev-parse", "HEAD"]), fx.head_oid);
        assert_eq!(
            git_ok(ws.path(), &["config", "user.name"]),
            "minion-maintainer"
        );
        assert_eq!(
            git_ok(ws.path(), &["config", "user.email"]),
            "minion-maintainer@users.noreply.github.com"
        );
        assert_eq!(ws.new_head().await.unwrap(), None);

        let path = ws.path().to_path_buf();
        cleanup(ws);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn clone_rejects_changed_remote_head_and_removes_directory() {
        let fx = Fixture::new();
        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let stale_oid = "0".repeat(40);
        let err = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: &fx.branch,
            head_oid: &stale_oid,
            token: "",
        })
        .await
        .unwrap_err();

        let message = format!("{err:#}");
        assert!(message.contains("remote head changed"), "{message}");
        assert!(
            dir_entries(&work_root).is_empty(),
            "partial clone should have been removed: {:?}",
            dir_entries(&work_root)
        );
    }

    #[tokio::test]
    async fn clone_failure_removes_directory_and_reports_stderr() {
        let fx = Fixture::new();
        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let err = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: "no-such-branch",
            head_oid: &fx.head_oid,
            token: "",
        })
        .await
        .unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("no-such-branch") || message.contains("remote branch"),
            "{message}"
        );
        assert!(dir_entries(&work_root).is_empty());
    }

    #[tokio::test]
    async fn new_head_returns_none_then_new_commit_sha() {
        let fx = Fixture::new();
        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let ws = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: &fx.branch,
            head_oid: &fx.head_oid,
            token: "",
        })
        .await
        .unwrap();

        assert_eq!(ws.new_head().await.unwrap(), None);
        commit_file(ws.path(), "fix.txt", "fix\n", "fix");
        let new_sha = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_ne!(new_sha, fx.head_oid);
        assert_eq!(ws.new_head().await.unwrap(), Some(new_sha));
        cleanup(ws);
    }

    #[tokio::test]
    async fn new_head_rejects_rewritten_history() {
        let fx = Fixture::new();
        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let ws = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: &fx.branch,
            head_oid: &fx.head_oid,
            token: "",
        })
        .await
        .unwrap();

        // Drop the original head commit and commit something different in its
        // place, so the original head is no longer an ancestor of HEAD.
        git_ok(ws.path(), &["reset", "--hard", "HEAD~1"]);
        commit_file(ws.path(), "other.txt", "rewritten\n", "rewritten");
        let rewritten_head = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_ne!(rewritten_head, fx.head_oid);
        // Sanity check the fixture: the original head really is not an ancestor.
        let ancestor = git(
            ws.path(),
            &["merge-base", "--is-ancestor", &fx.head_oid, "HEAD"],
        );
        assert_eq!(ancestor.status.code(), Some(1));

        let err = ws.new_head().await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("history was rewritten"), "{message}");
        cleanup(ws);
    }

    #[tokio::test]
    async fn push_updates_bare_branch_from_shallow_clone() {
        let fx = Fixture::new();
        // More than the clone depth so the clone is actually shallow.
        for index in 0..55 {
            commit_file(
                &fx.seed,
                "history.txt",
                &format!("line {index}\n"),
                &format!("history {index}"),
            );
        }
        git_ok(
            &fx.seed,
            &[
                "push",
                "-q",
                fx.bare.to_str().unwrap(),
                &format!("HEAD:refs/heads/{}", fx.branch),
            ],
        );
        let head_oid = git_ok(&fx.seed, &["rev-parse", "HEAD"]);

        let work_root = fx.work_root();
        let base_url = fx.base_url();
        let ws = clone_pr(&CloneOptions {
            work_root: &work_root,
            key: "owner/repo#123",
            git_base_url: &base_url,
            repo: "owner/repo",
            head_ref: &fx.branch,
            head_oid: &head_oid,
            token: "",
        })
        .await
        .unwrap();

        assert_eq!(
            git_ok(ws.path(), &["rev-parse", "--is-shallow-repository"]),
            "true"
        );
        assert_eq!(git_ok(ws.path(), &["rev-list", "--count", "HEAD"]), "50");

        assert_eq!(fx.bare_ref(&fx.branch), head_oid);

        commit_file(ws.path(), "fix.txt", "fix\n", "fix");
        let new_sha = git_ok(ws.path(), &["rev-parse", "HEAD"]);
        assert_eq!(ws.new_head().await.unwrap(), Some(new_sha.clone()));

        ws.push("").await.unwrap();

        assert_eq!(fx.bare_ref(&fx.branch), new_sha);
        cleanup(ws);
    }

    #[test]
    fn cleanup_and_remove_workspace_dir_ignore_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        remove_workspace_dir(&missing);
        assert!(!missing.exists());

        let dir = tmp.path().join("plain");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/file"), "x").unwrap();
        remove_workspace_dir(&dir);
        assert!(!dir.exists());
        assert!(tmp.path().exists());
    }

    #[test]
    fn https_auth_is_passed_only_through_the_environment() {
        fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
            cmd.as_std()
                .get_envs()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.map(|value| value.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        }

        let mut https_cmd = Command::new("git");
        apply_https_auth(&mut https_cmd, "https://github.com", "s3cret");
        let https_envs = envs(&https_cmd);
        assert!(https_envs.contains(&("GIT_CONFIG_COUNT".into(), Some("1".into()))));
        assert!(https_envs.contains(&("GIT_CONFIG_KEY_0".into(), Some("http.extraheader".into()))));
        let header = format!(
            "Authorization: Basic {}",
            base64::engine::general_purpose::STANDARD.encode("x-access-token:s3cret")
        );
        assert!(https_envs.contains(&("GIT_CONFIG_VALUE_0".into(), Some(header))));
        // The token is only in the environment, never in argv.
        let args: Vec<_> = https_cmd.as_std().get_args().collect();
        assert!(args.is_empty());
        assert!(!format!("{args:?}").contains("s3cret"));

        let mut file_cmd = Command::new("git");
        apply_https_auth(&mut file_cmd, "file:///tmp/repo", "s3cret");
        assert!(envs(&file_cmd).is_empty());

        let mut empty_token_cmd = Command::new("git");
        apply_https_auth(&mut empty_token_cmd, "https://github.com", "");
        assert!(envs(&empty_token_cmd).is_empty());
    }

    #[test]
    fn workspace_directory_name_is_sanitized() {
        let base = dir_name_base("Owner/Repo#12 weird");
        assert!(base.starts_with("Owner-Repo-12-weird-"), "{base}");
        assert!(
            base.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_')),
            "{base}"
        );
        assert!(dir_name_base("").starts_with("workspace-"));
        assert!(dir_name_base("ok.name_1-2").starts_with("ok.name_1-2-"));
    }
}
