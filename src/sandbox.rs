use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::task::JoinHandle;

use crate::config::{SandboxBackend, SandboxConfig};

/// How long to wait for output pipes to reach EOF once the direct child is
/// gone. A grandchild that inherited the pipes can hold them open; the readers
/// are aborted after this grace period instead of hanging the run.
const READER_GRACE: Duration = Duration::from_secs(1);
const STDIN_GRACE: Duration = Duration::from_millis(500);

/// Starting a session container may have to pull the image first, so it gets
/// its own generous timeout instead of the caller's command timeout.
const CONTAINER_START_TIMEOUT: Duration = Duration::from_secs(300);
/// Bounded timeout for best-effort container removal (`rm -f`).
const CONTAINER_REMOVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Label on every session container, so leftovers from a crashed daemon can
/// be listed and removed by hand.
pub const CONTAINER_LABEL: &str = "minion-maintainer=1";
/// The session container's main process: a portable POSIX shell loop that
/// keeps the container alive until it is removed.
const CONTAINER_HOLD_COMMAND: &str = "while :; do sleep 3600; done";
const CONTAINER_NAME_PREFIX: &str = "minion";
const CONTAINER_NAME_FALLBACK: &str = "workspace";
/// Longest container name the runtime accepts (also the DNS label limit).
const CONTAINER_NAME_MAX_LEN: usize = 63;

/// Sequence number part of every session container name, so two sessions in
/// the same process (and concurrent minion processes, with the pid) never pick
/// the same name. Names are never reused.
static CONTAINER_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_container_seq() -> u64 {
    CONTAINER_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Captured result of one command executed in the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs commands on the host, in a container, or through a custom wrapper.
#[derive(Debug, Clone)]
pub struct Sandbox {
    config: SandboxConfig,
    env_allowlist: Vec<String>,
}

impl Sandbox {
    pub fn new(cfg: &SandboxConfig, env_allowlist: &[String]) -> Result<Sandbox> {
        validate(cfg)?;
        Ok(Sandbox {
            config: cfg.clone(),
            env_allowlist: env_allowlist.to_vec(),
        })
    }

    /// Runs `argv` in `workdir`, feeding `stdin` when given, and returns the
    /// captured output. On timeout the direct child is killed and
    /// `timed_out` is set.
    pub async fn run(
        &self,
        workdir: &Path,
        argv: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        ensure!(!argv.is_empty(), "sandbox command must not be empty");
        let cmd = self.build_command(workdir, argv, stdin.is_some()).await?;
        execute(cmd, stdin, timeout).await
    }

    /// Creates a session for `workdir`. Host and custom sessions wrap
    /// `run` unchanged; a container session lazily starts one detached
    /// container on its first `run` and reuses it for every later command,
    /// so tool state persists across commands. Construction itself runs
    /// nothing. Callers must call `SandboxSession::finish` in every path;
    /// cleanup cannot happen on drop because removal is asynchronous.
    pub async fn session(&self, workdir: &Path) -> Result<SandboxSession> {
        Ok(SandboxSession {
            sandbox: self.clone(),
            workdir: workdir.to_path_buf(),
            container: None,
        })
    }

    async fn build_command(
        &self,
        workdir: &Path,
        argv: &[String],
        has_stdin: bool,
    ) -> Result<Command> {
        let full: Vec<String> = match self.config.backend {
            SandboxBackend::Host => argv.to_vec(),
            SandboxBackend::Container => {
                let runtime = resolve_runtime(self.config.runtime.as_deref()).await?;
                let uid = host_id("-u")?;
                let gid = host_id("-g")?;
                let env_names = forwarded_env_names(&self.env_allowlist, |name| {
                    std::env::var_os(name).is_some()
                });
                container_argv(
                    &runtime,
                    &self.config,
                    workdir,
                    argv,
                    has_stdin,
                    &uid,
                    &gid,
                    &env_names,
                )?
            }
            SandboxBackend::Custom => {
                let workdir_str = workdir.to_string_lossy();
                custom_argv(&self.config.command, &workdir_str, argv)
            }
        };

        let mut cmd = command_from_argv(&full);
        cmd.current_dir(workdir);
        Ok(cmd)
    }
}

/// A running session container: the runtime that started it and its unique
/// name. Each session owns its container; containers are never shared across
/// attempts or workspaces, and names are never reused.
#[derive(Debug)]
struct SessionContainer {
    runtime: String,
    name: String,
}

/// One session of commands in a workspace. Host and custom backends delegate
/// every `run` to the same one-shot execution as `Sandbox::run` (they already
/// share the host environment). The container backend starts one detached
/// container lazily on the first `run` and executes every command in it with
/// `runtime exec`, so installed packages, caches, build outputs outside the
/// bind mount and background jobs persist across commands.
///
/// The container is removed by `finish`, and replaced after a timed-out
/// command. Cleanup on drop is not possible without async, so callers must
/// call `finish()` on every path.
#[derive(Debug)]
pub struct SandboxSession {
    sandbox: Sandbox,
    workdir: PathBuf,
    container: Option<SessionContainer>,
}

impl SandboxSession {
    /// Runs `argv` in the session's workspace. On the container backend the
    /// first call starts the session container; later calls exec into it. A
    /// timed-out exec kills the client, force-removes the container (so the
    /// in-container command does not survive) and clears the state so the
    /// next call starts a fresh container. On timeout `timed_out` is set and
    /// the partial output is returned like `Sandbox::run`.
    pub async fn run(
        &mut self,
        argv: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        ensure!(!argv.is_empty(), "sandbox command must not be empty");
        if self.sandbox.config.backend != SandboxBackend::Container {
            return self.sandbox.run(&self.workdir, argv, stdin, timeout).await;
        }

        if self.container.is_none() {
            self.start_container().await?;
        }
        let container = self.container.as_ref().expect("container was just started");
        let exec_argv =
            container_exec_argv(&container.runtime, &container.name, argv, stdin.is_some());
        let mut cmd = command_from_argv(&exec_argv);
        cmd.current_dir(&self.workdir);
        let output = execute(cmd, stdin, timeout).await?;
        if output.timed_out {
            // The CLI client was killed, but the in-container process may
            // still be running. Remove the container so nothing survives and
            // the next call starts a fresh one.
            self.remove_container().await;
        }
        Ok(output)
    }

    /// Removes the session container, if one was started. Best effort:
    /// errors are ignored and the state is always cleared, so calling
    /// `finish` again is a no-op. Must be called on every path, including
    /// errors and timeouts.
    pub async fn finish(&mut self) {
        self.remove_container().await;
    }

    async fn start_container(&mut self) -> Result<()> {
        let runtime = resolve_runtime(self.sandbox.config.runtime.as_deref()).await?;
        let uid = host_id("-u")?;
        let gid = host_id("-g")?;
        let env_names = forwarded_env_names(&self.sandbox.env_allowlist, |name| {
            std::env::var_os(name).is_some()
        });
        let name = container_name(&self.workdir, std::process::id(), next_container_seq());
        let start_argv = container_start_argv(
            &runtime,
            &self.sandbox.config,
            &self.workdir,
            &name,
            &uid,
            &gid,
            &env_names,
        )?;
        let mut cmd = command_from_argv(&start_argv);
        cmd.current_dir(&self.workdir);
        // The first start may pull the image, so it gets its own timeout.
        let output = execute(cmd, None, CONTAINER_START_TIMEOUT)
            .await
            .with_context(|| format!("failed to start sandbox container {name}"))?;
        if !output.success {
            // Include stderr; never echo stdout, which holds the container id.
            let detail = if output.timed_out {
                format!("timed out after {}s", CONTAINER_START_TIMEOUT.as_secs())
            } else {
                let stderr = output.stderr.trim();
                if stderr.is_empty() {
                    format!("exit code {:?}", output.exit_code)
                } else {
                    format!("exit code {:?}: {stderr}", output.exit_code)
                }
            };
            bail!("failed to start sandbox container {name}: {detail}");
        }
        self.container = Some(SessionContainer { runtime, name });
        Ok(())
    }

    /// Force-removes the session container, ignoring every error. Clears the
    /// state first so a failed removal is never retried by `finish`. Runs in
    /// the process's current directory, since the workspace may already be
    /// gone when `finish` is called.
    async fn remove_container(&mut self) {
        let Some(container) = self.container.take() else {
            return;
        };
        let argv = container_remove_argv(&container.runtime, &container.name);
        let cmd = command_from_argv(&argv);
        let _ = execute(cmd, None, CONTAINER_REMOVE_TIMEOUT).await;
    }
}

fn command_from_argv(argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}

fn validate(cfg: &SandboxConfig) -> Result<()> {
    match cfg.backend {
        SandboxBackend::Host => {}
        SandboxBackend::Container => {
            ensure!(
                cfg.image
                    .as_deref()
                    .is_some_and(|image| !image.trim().is_empty()),
                "sandbox.image is required when sandbox.backend is \"container\""
            );
        }
        SandboxBackend::Custom => {
            ensure!(
                !cfg.command.is_empty(),
                "sandbox.command must not be empty when sandbox.backend is \"custom\""
            );
        }
    }
    Ok(())
}

/// Picks the container runtime: the configured one, else the first of podman
/// and docker that answers `--version`.
async fn resolve_runtime(configured: Option<&str>) -> Result<String> {
    if let Some(runtime) = configured.map(str::trim).filter(|name| !name.is_empty()) {
        return Ok(runtime.to_string());
    }
    for candidate in ["podman", "docker"] {
        let status = Command::new(candidate)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if matches!(status, Ok(status) if status.success()) {
            return Ok(candidate.to_string());
        }
    }
    bail!(
        "container sandbox requires podman or docker: neither `podman --version` nor `docker --version` succeeded"
    );
}

/// Reads the current user's uid or gid with `id`.
fn host_id(flag: &str) -> Result<String> {
    let output = std::process::Command::new("id")
        .arg(flag)
        .output()
        .with_context(|| format!("failed to run `id {flag}`"))?;
    if !output.status.success() {
        bail!(
            "`id {flag}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    ensure!(!value.is_empty(), "`id {flag}` returned empty output");
    Ok(value)
}

/// Keeps allowlisted environment variable names that the host actually has.
/// Names only: values are looked up by the container runtime, never put on
/// the command line.
fn forwarded_env_names(allowlist: &[String], is_set: impl Fn(&str) -> bool) -> Vec<String> {
    allowlist
        .iter()
        .filter(|name| is_set(name))
        .cloned()
        .collect()
}

/// Builds the full container argv, including the runtime as the first token.
#[allow(clippy::too_many_arguments)]
fn container_argv(
    runtime: &str,
    cfg: &SandboxConfig,
    workdir: &Path,
    argv: &[String],
    has_stdin: bool,
    uid: &str,
    gid: &str,
    env_names: &[String],
) -> Result<Vec<String>> {
    let image = cfg
        .image
        .as_deref()
        .filter(|image| !image.trim().is_empty())
        .context("sandbox.image is required when sandbox.backend is \"container\"")?;

    let mut full = vec![runtime.to_string(), "run".to_string(), "--rm".to_string()];
    if has_stdin {
        full.push("-i".to_string());
    }
    full.push("--user".to_string());
    full.push(format!("{uid}:{gid}"));
    full.push("-v".to_string());
    full.push(format!("{}:/work", workdir.display()));
    full.push("-w".to_string());
    full.push("/work".to_string());
    full.push("-e".to_string());
    full.push("HOME=/tmp".to_string());
    full.extend(cfg.extra_args.iter().cloned());
    for name in env_names {
        full.push("-e".to_string());
        full.push(name.clone());
    }
    full.push(image.to_string());
    full.extend(argv.iter().cloned());
    Ok(full)
}

/// Builds the argv that starts a detached session container: one long-lived
/// shell loop keeps it alive (`--rm` removes it when that process ends or the
/// container is force-removed). Workdir, user, HOME and forwarded env names
/// are set on the container, so later `exec` calls inherit them.
#[allow(clippy::too_many_arguments)]
pub fn container_start_argv(
    runtime: &str,
    cfg: &SandboxConfig,
    workdir: &Path,
    name: &str,
    uid: &str,
    gid: &str,
    env_names: &[String],
) -> Result<Vec<String>> {
    let image = cfg
        .image
        .as_deref()
        .filter(|image| !image.trim().is_empty())
        .context("sandbox.image is required when sandbox.backend is \"container\"")?;

    let mut full = vec![
        runtime.to_string(),
        "run".to_string(),
        "--rm".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--label".to_string(),
        CONTAINER_LABEL.to_string(),
        "--user".to_string(),
        format!("{uid}:{gid}"),
        "-v".to_string(),
        format!("{}:/work", workdir.display()),
        "-w".to_string(),
        "/work".to_string(),
        "-e".to_string(),
        "HOME=/tmp".to_string(),
    ];
    full.extend(cfg.extra_args.iter().cloned());
    for env_name in env_names {
        full.push("-e".to_string());
        full.push(env_name.clone());
    }
    full.push(image.to_string());
    // `sh -c` is portable across images that provide /bin/sh.
    full.push("sh".to_string());
    full.push("-c".to_string());
    full.push(CONTAINER_HOLD_COMMAND.to_string());
    Ok(full)
}

/// Builds the argv that executes a command in an existing session container.
/// The working directory and environment were set when the container started
/// and are inherited by `exec`; `-i` is added when stdin is piped.
pub fn container_exec_argv(
    runtime: &str,
    name: &str,
    argv: &[String],
    has_stdin: bool,
) -> Vec<String> {
    let mut full = vec![runtime.to_string(), "exec".to_string()];
    if has_stdin {
        full.push("-i".to_string());
    }
    full.push("-w".to_string());
    full.push("/work".to_string());
    full.push(name.to_string());
    full.extend(argv.iter().cloned());
    full
}

/// Builds the argv that force-removes a session container (used by `finish`
/// and after a timed-out exec).
pub fn container_remove_argv(runtime: &str, name: &str) -> Vec<String> {
    vec![
        runtime.to_string(),
        "rm".to_string(),
        "-f".to_string(),
        name.to_string(),
    ]
}

/// Builds a unique, valid container name for a session: `minion-<sanitized
/// workdir>-<pid>-<seq>`. The workspace directory's file name is sanitized by
/// lowercasing ASCII letters, replacing every other character (non-ASCII or
/// outside `[a-z0-9]`) with `-`, and trimming leading and trailing `-`; an
/// empty result falls back to `workspace`. The sanitized part is capped so the
/// whole name is at most 63 characters, and trailing `-` are trimmed again
/// after the cut. Names are never reused.
pub fn container_name(workdir: &Path, pid: u32, seq: u64) -> String {
    let raw = workdir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = sanitized.trim_matches('-');
    let base = if base.is_empty() {
        CONTAINER_NAME_FALLBACK
    } else {
        base
    };
    let suffix = format!("-{pid}-{seq}");
    let fixed = CONTAINER_NAME_PREFIX.len() + 1 + suffix.len();
    let max_base = CONTAINER_NAME_MAX_LEN.saturating_sub(fixed);
    let mut trimmed = base.chars().take(max_base).collect::<String>();
    while trimmed.ends_with('-') {
        trimmed.pop();
    }
    if trimmed.is_empty() {
        trimmed = CONTAINER_NAME_FALLBACK.to_string();
    }
    format!("{CONTAINER_NAME_PREFIX}-{trimmed}{suffix}")
}

/// Prepends the custom wrapper command, replacing `{workdir}` in every token.
fn custom_argv(command: &[String], workdir: &str, argv: &[String]) -> Vec<String> {
    let mut full: Vec<String> = command
        .iter()
        .map(|token| token.replace("{workdir}", workdir))
        .collect();
    full.extend(argv.iter().cloned());
    full
}

/// Splits the agent command into argv and optional stdin. Every token equal
/// to `{prompt}` is replaced with the prompt; otherwise the prompt goes to
/// the command's stdin.
pub fn prompt_argv(command: &[String], prompt: &str) -> (Vec<String>, Option<String>) {
    let mut replaced = false;
    let argv: Vec<String> = command
        .iter()
        .map(|token| {
            if token == "{prompt}" {
                replaced = true;
                prompt.to_string()
            } else {
                token.clone()
            }
        })
        .collect();
    if replaced {
        (argv, None)
    } else {
        (command.to_vec(), Some(prompt.to_string()))
    }
}

async fn execute(
    mut cmd: Command,
    stdin: Option<&str>,
    timeout: Duration,
) -> Result<CommandOutput> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {:?}", cmd.as_std().get_program()))?;

    let stdin_task = match stdin {
        Some(text) => {
            let handle = child.stdin.take();
            let data = text.as_bytes().to_vec();
            handle.map(|handle| tokio::spawn(write_stdin(handle, data)))
        }
        None => None,
    };
    let stdout_task = child.stdout.take().map(|mut pipe| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            pipe.read_to_end(&mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
    });
    let stderr_task = child.stderr.take().map(|mut pipe| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            pipe.read_to_end(&mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
    });

    let timed_out;
    let wait_result = tokio::select! {
        result = child.wait() => {
            timed_out = false;
            result
        }
        _ = tokio::time::sleep(timeout) => {
            timed_out = true;
            let _ = child.kill().await;
            child.wait().await
        }
    };

    let (stdout, stderr, ()) = tokio::join!(
        collect_pipe(stdout_task, READER_GRACE),
        collect_pipe(stderr_task, READER_GRACE),
        finish_task(stdin_task, STDIN_GRACE),
    );

    let (exit_code, success) = match wait_result {
        Ok(status) => (status.code(), status.success() && !timed_out),
        Err(_) if timed_out => (None, false),
        Err(err) => return Err(err).context("failed to wait for sandbox command"),
    };

    Ok(CommandOutput {
        exit_code,
        success,
        timed_out,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

async fn write_stdin(mut handle: ChildStdin, data: Vec<u8>) {
    let _ = handle.write_all(&data).await;
    let _ = handle.shutdown().await;
}

async fn collect_pipe(
    handle: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    grace: Duration,
) -> Vec<u8> {
    let Some(mut handle) = handle else {
        return Vec::new();
    };
    match tokio::time::timeout(grace, &mut handle).await {
        Ok(Ok(Ok(bytes))) => bytes,
        Ok(_) => Vec::new(),
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            Vec::new()
        }
    }
}

async fn finish_task(handle: Option<JoinHandle<()>>, grace: Duration) {
    let Some(mut handle) = handle else {
        return;
    };
    if tokio::time::timeout(grace, &mut handle).await.is_err() {
        handle.abort();
        let _ = handle.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn host_sandbox() -> Sandbox {
        Sandbox::new(&SandboxConfig::default(), &[]).unwrap()
    }

    #[tokio::test]
    async fn host_captures_stdout_stderr_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "echo hello; echo err >&2; exit 3"]);
        let out = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap();

        assert_eq!(
            out,
            CommandOutput {
                exit_code: Some(3),
                success: false,
                timed_out: false,
                stdout: "hello\n".to_string(),
                stderr: "err\n".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn host_reports_success_for_zero_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "echo ok"]);
        let out = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap();

        assert_eq!(out.exit_code, Some(0));
        assert!(out.success);
        assert!(!out.timed_out);
        assert_eq!(out.stdout, "ok\n");
        assert_eq!(out.stderr, "");
    }

    #[tokio::test]
    async fn host_delivers_stdin_and_closes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "cat"]);
        let out = host_sandbox()
            .run(tmp.path(), &argv, Some("abc"), Duration::from_secs(10))
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "abc");
    }

    #[tokio::test]
    async fn host_delivers_large_stdin_while_reading_output() {
        let tmp = tempfile::tempdir().unwrap();
        // Far bigger than a pipe buffer, and the child writes before reading.
        let prompt = "p".repeat(256 * 1024);
        let argv = strings(&["sh", "-c", "echo ready; cat"]);
        let out = host_sandbox()
            .run(tmp.path(), &argv, Some(&prompt), Duration::from_secs(10))
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, format!("ready\n{prompt}"));
    }

    #[tokio::test]
    async fn host_timeout_kills_child_and_returns_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "sleep 5"]);
        let started = Instant::now();
        let out = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_millis(200))
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert!(out.timed_out, "{out:?}");
        assert!(!out.success, "{out:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "timed out run took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn timeout_does_not_hang_on_grandchild_holding_pipes() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "sleep 5 & wait"]);
        let started = Instant::now();
        let out = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_millis(200))
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert!(out.timed_out, "{out:?}");
        assert!(!out.success, "{out:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "timed out run took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn host_runs_in_workdir() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["sh", "-c", "pwd"]);
        let out = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        let printed = std::path::PathBuf::from(out.stdout.trim());
        let expected = std::fs::canonicalize(tmp.path()).unwrap();
        let actual = std::fs::canonicalize(&printed).unwrap();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn empty_argv_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let err = host_sandbox()
            .run(tmp.path(), &[], None, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("must not be empty"), "{err:#}");
    }

    #[tokio::test]
    async fn spawn_failure_is_an_error_naming_the_program() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = strings(&["minion-maintainer-no-such-program"]);
        let err = host_sandbox()
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("minion-maintainer-no-such-program"),
            "{message}"
        );
    }

    #[test]
    fn prompt_argv_replaces_every_prompt_token() {
        let command = strings(&["agent", "--prompt", "{prompt}", "x-{prompt}", "{prompt}"]);
        let (argv, stdin) = prompt_argv(&command, "do the thing");

        assert_eq!(
            argv,
            strings(&[
                "agent",
                "--prompt",
                "do the thing",
                "x-{prompt}",
                "do the thing"
            ])
        );
        assert_eq!(stdin, None);
    }

    #[test]
    fn prompt_argv_without_prompt_token_returns_command_and_stdin() {
        let command = strings(&["agent", "run", "--auto"]);
        let (argv, stdin) = prompt_argv(&command, "do the thing");

        assert_eq!(argv, command);
        assert_eq!(stdin.as_deref(), Some("do the thing"));
    }

    #[tokio::test]
    async fn custom_backend_prepends_wrapper_and_appends_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SandboxConfig {
            backend: SandboxBackend::Custom,
            command: strings(&["sh", "-c", "echo wrapper \"$0\"; exec \"$@\"", "wrapper"]),
            ..SandboxConfig::default()
        };
        let sandbox = Sandbox::new(&cfg, &[]).unwrap();
        let argv = strings(&["sh", "-c", "echo inner"]);
        let out = sandbox
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "wrapper wrapper\ninner\n");
    }

    #[tokio::test]
    async fn custom_backend_replaces_workdir_in_every_token() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().to_string_lossy().into_owned();
        let cfg = SandboxConfig {
            backend: SandboxBackend::Custom,
            command: strings(&["sh", "-c", "echo {workdir}"]),
            ..SandboxConfig::default()
        };
        let sandbox = Sandbox::new(&cfg, &[]).unwrap();
        let argv = strings(&["sh", "-c", "true"]);
        let out = sandbox
            .run(tmp.path(), &argv, None, Duration::from_secs(10))
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout.trim(), workdir);

        let replaced = custom_argv(
            &strings(&["wrap", "--dir={workdir}", "{workdir}", "plain"]),
            "/work/here",
            &strings(&["cmd", "--flag"]),
        );
        assert_eq!(
            replaced,
            strings(&[
                "wrap",
                "--dir=/work/here",
                "/work/here",
                "plain",
                "cmd",
                "--flag"
            ])
        );
    }

    #[tokio::test]
    async fn custom_backend_runs_in_workdir_and_forwards_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SandboxConfig {
            backend: SandboxBackend::Custom,
            command: strings(&["sh", "-c", "pwd; cat"]),
            ..SandboxConfig::default()
        };
        let sandbox = Sandbox::new(&cfg, &[]).unwrap();
        let out = sandbox
            .run(
                tmp.path(),
                &strings(&["ignored", "argv"]),
                Some("from-stdin"),
                Duration::from_secs(10),
            )
            .await
            .unwrap();

        assert!(out.success, "{out:?}");
        let expected = std::fs::canonicalize(tmp.path()).unwrap();
        let mut lines = out.stdout.lines();
        let printed = std::path::PathBuf::from(lines.next().unwrap());
        assert_eq!(std::fs::canonicalize(printed).unwrap(), expected);
        assert_eq!(lines.next(), Some("from-stdin"));
    }

    #[test]
    fn new_validates_container_and_custom_requirements() {
        let container_without_image = SandboxConfig {
            backend: SandboxBackend::Container,
            image: None,
            ..SandboxConfig::default()
        };
        assert!(Sandbox::new(&container_without_image, &[]).is_err());

        let container_blank_image = SandboxConfig {
            image: Some("   ".to_string()),
            ..container_without_image.clone()
        };
        assert!(Sandbox::new(&container_blank_image, &[]).is_err());

        let container_ok = SandboxConfig {
            image: Some("ubuntu:24.04".to_string()),
            ..container_without_image
        };
        assert!(Sandbox::new(&container_ok, &[]).is_ok());

        let custom_without_command = SandboxConfig {
            backend: SandboxBackend::Custom,
            command: Vec::new(),
            ..SandboxConfig::default()
        };
        assert!(Sandbox::new(&custom_without_command, &[]).is_err());

        let custom_ok = SandboxConfig {
            command: strings(&["wrapper"]),
            ..custom_without_command
        };
        assert!(Sandbox::new(&custom_ok, &[]).is_ok());

        assert!(Sandbox::new(&SandboxConfig::default(), &[]).is_ok());
    }

    #[test]
    fn forwarded_env_names_keep_only_names_present_on_host() {
        let allowlist = strings(&["PRESENT", "MISSING", "ALSO_PRESENT"]);
        let names = forwarded_env_names(&allowlist, |name| {
            matches!(name, "PRESENT" | "ALSO_PRESENT")
        });
        assert_eq!(names, strings(&["PRESENT", "ALSO_PRESENT"]));
        assert!(forwarded_env_names(&[], |_| true).is_empty());
    }

    #[test]
    fn container_argv_orders_flags_env_extra_args_image_and_argv() {
        let cfg = SandboxConfig {
            backend: SandboxBackend::Container,
            image: Some("ghcr.io/example/agent:1".to_string()),
            runtime: None,
            extra_args: strings(&["--network", "none", "--cap-drop=ALL"]),
            command: Vec::new(),
        };
        let workdir = Path::new("/tmp/work/owner-repo-123-1-2");
        let argv = strings(&["agent", "--go"]);
        let env_names = strings(&["PRESENT", "ALSO_PRESENT"]);

        let full = container_argv(
            "podman", &cfg, workdir, &argv, true, "1000", "1001", &env_names,
        )
        .unwrap();
        assert_eq!(
            full,
            strings(&[
                "podman",
                "run",
                "--rm",
                "-i",
                "--user",
                "1000:1001",
                "-v",
                "/tmp/work/owner-repo-123-1-2:/work",
                "-w",
                "/work",
                "-e",
                "HOME=/tmp",
                "--network",
                "none",
                "--cap-drop=ALL",
                "-e",
                "PRESENT",
                "-e",
                "ALSO_PRESENT",
                "ghcr.io/example/agent:1",
                "agent",
                "--go",
            ])
        );

        let no_stdin =
            container_argv("docker", &cfg, workdir, &argv, false, "0", "0", &[]).unwrap();
        assert_eq!(
            no_stdin,
            strings(&[
                "docker",
                "run",
                "--rm",
                "--user",
                "0:0",
                "-v",
                "/tmp/work/owner-repo-123-1-2:/work",
                "-w",
                "/work",
                "-e",
                "HOME=/tmp",
                "--network",
                "none",
                "--cap-drop=ALL",
                "ghcr.io/example/agent:1",
                "agent",
                "--go",
            ])
        );
    }

    #[test]
    fn container_argv_requires_an_image() {
        let cfg = SandboxConfig {
            backend: SandboxBackend::Container,
            ..SandboxConfig::default()
        };
        let err = container_argv(
            "docker",
            &cfg,
            Path::new("/tmp/work"),
            &strings(&["true"]),
            false,
            "0",
            "0",
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("sandbox.image"), "{err:#}");
    }

    #[test]
    fn container_start_argv_starts_a_detached_labelled_container_with_a_hold_loop() {
        let cfg = SandboxConfig {
            backend: SandboxBackend::Container,
            image: Some("ghcr.io/example/agent:1".to_string()),
            runtime: None,
            extra_args: strings(&["--network", "none"]),
            command: Vec::new(),
        };
        let workdir = Path::new("/tmp/work/owner-repo-123");
        let env_names = strings(&["PRESENT", "ALSO_PRESENT"]);
        let full = container_start_argv(
            "podman",
            &cfg,
            workdir,
            "minion-owner-repo-123-42-7",
            "1000",
            "1001",
            &env_names,
        )
        .unwrap();
        assert_eq!(
            full,
            strings(&[
                "podman",
                "run",
                "--rm",
                "-d",
                "--name",
                "minion-owner-repo-123-42-7",
                "--label",
                "minion-maintainer=1",
                "--user",
                "1000:1001",
                "-v",
                "/tmp/work/owner-repo-123:/work",
                "-w",
                "/work",
                "-e",
                "HOME=/tmp",
                "--network",
                "none",
                "-e",
                "PRESENT",
                "-e",
                "ALSO_PRESENT",
                "ghcr.io/example/agent:1",
                "sh",
                "-c",
                "while :; do sleep 3600; done",
            ])
        );

        let cfg_no_image = SandboxConfig {
            backend: SandboxBackend::Container,
            ..SandboxConfig::default()
        };
        let err = container_start_argv(
            "docker",
            &cfg_no_image,
            workdir,
            "minion-x-1-1",
            "0",
            "0",
            &[],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("sandbox.image"), "{err:#}");
    }

    #[test]
    fn container_exec_and_remove_argv_build_the_expected_commands() {
        let argv = strings(&["bash", "-lc", "echo hi"]);
        assert_eq!(
            container_exec_argv("podman", "minion-x-42-1", &argv, false),
            strings(&[
                "podman",
                "exec",
                "-w",
                "/work",
                "minion-x-42-1",
                "bash",
                "-lc",
                "echo hi",
            ])
        );
        assert_eq!(
            container_exec_argv("docker", "minion-x-42-1", &argv, true),
            strings(&[
                "docker",
                "exec",
                "-i",
                "-w",
                "/work",
                "minion-x-42-1",
                "bash",
                "-lc",
                "echo hi",
            ])
        );
        assert_eq!(
            container_remove_argv("podman", "minion-x-42-1"),
            strings(&["podman", "rm", "-f", "minion-x-42-1"])
        );
    }

    #[test]
    fn container_name_sanitizes_workdir_and_appends_pid_and_sequence() {
        assert_eq!(
            container_name(Path::new("/tmp/work/Owner-Repo_123.1"), 42, 7),
            "minion-owner-repo-123-1-42-7"
        );
        // Every non-alphanumeric character becomes a dash; leading and
        // trailing dashes are trimmed.
        assert_eq!(
            container_name(Path::new("/tmp/--My  Repo!!(v2)--"), 1, 2),
            "minion-my--repo---v2-1-2"
        );
        // Non-ASCII characters also become dashes.
        assert_eq!(
            container_name(Path::new("/tmp/caf\u{e9} repo"), 9, 3),
            "minion-caf--repo-9-3"
        );
        // A directory name with nothing usable falls back to "workspace".
        assert_eq!(
            container_name(Path::new("/tmp/---"), 5, 1),
            "minion-workspace-5-1"
        );
        // A workdir without a file name also falls back.
        assert_eq!(container_name(Path::new("/"), 5, 1), "minion-workspace-5-1");
        assert_eq!(container_name(Path::new(""), 5, 1), "minion-workspace-5-1");

        // Every name is a valid container name: at most 63 characters, no
        // trailing dash, only lowercase alphanumerics and dashes, and unique
        // per sequence number.
        let long = format!("/tmp/{}", "A".repeat(200));
        let name = container_name(Path::new(&long), 12345, 99);
        assert!(name.len() <= 63, "{name} ({})", name.len());
        assert!(name.starts_with("minion-aaa"), "{name}");
        assert!(name.ends_with("-12345-99"), "{name}");
        assert!(!name.ends_with('-'), "{name}");
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'),
            "{name}"
        );
        assert!(
            name.chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
        );

        // The sanitized base gets 63 - len("minion-") - len("-7-8") = 52
        // characters; a dash right at the cut is dropped so the trimmed base
        // never ends in a dash before the suffix.
        let cut = format!("/tmp/{}--{}", "a".repeat(52), "b".repeat(50));
        let name = container_name(Path::new(&cut), 7, 8);
        assert_eq!(name, format!("minion-{}-7-8", "a".repeat(52)));
        assert_eq!(name.len(), 63, "{name}");

        // A dash earlier than the cut stays inside the sanitized part.
        let early = format!("/tmp/a-b-{}", "c".repeat(100));
        let name = container_name(Path::new(&early), 7, 8);
        assert!(name.starts_with("minion-a-b-c"), "{name}");

        let other = container_name(Path::new("/tmp/work/Owner-Repo_123.1"), 42, 8);
        assert_ne!(
            container_name(Path::new("/tmp/work/Owner-Repo_123.1"), 42, 7),
            other
        );
    }

    #[test]
    fn next_container_seq_increases_monotonically() {
        let first = next_container_seq();
        let second = next_container_seq();
        assert!(second > first, "{first} then {second}");
    }

    #[tokio::test]
    async fn resolve_runtime_keeps_configured_value_trimmed() {
        assert_eq!(
            resolve_runtime(Some("  /opt/fake-podman  ")).await.unwrap(),
            "/opt/fake-podman"
        );
        assert_eq!(resolve_runtime(Some("docker")).await.unwrap(), "docker");
    }

    /// Writes an executable fake container runtime that logs each invocation
    /// (args joined with `|`, one line per call) to `log` and behaves enough
    /// like podman/docker for session tests: `run -d` prints a fake container
    /// id (or fails with stderr when `fail_start` exists), `exec` skips the
    /// flags and container name and runs the command, `rm` succeeds.
    #[cfg(unix)]
    fn fake_runtime(dir: &Path, log: &Path, fail_start: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-runtime");
        let text = format!(
            r#"#!/bin/sh
log='{}'
fail='{}'
line=""
for arg in "$@"; do
  line="$line|$arg"
done
printf '%s\n' "$line" >> "$log"
cmd="$1"
shift
case "$cmd" in
  run)
    if [ -e "$fail" ]; then
      echo "image pull failed" >&2
      exit 125
    fi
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
  --version)
    exit 0
    ;;
esac
exit 0
"#,
            log.display(),
            fail_start.display()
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

    fn container_config(runtime: &Path) -> SandboxConfig {
        SandboxConfig {
            backend: SandboxBackend::Container,
            image: Some("example/agent:1".to_string()),
            runtime: Some(runtime.display().to_string()),
            ..SandboxConfig::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_session_starts_lazily_reuses_the_container_and_finishes_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("owner-repo-1");
        std::fs::create_dir_all(&workdir).unwrap();
        let log = tmp.path().join("runtime.log");
        let fail = tmp.path().join("fail-start");
        let runtime = fake_runtime(tmp.path(), &log, &fail);
        let sandbox = Sandbox::new(&container_config(&runtime), &[]).unwrap();

        let mut session = sandbox.session(&workdir).await.unwrap();
        assert!(
            runtime_calls(&log).is_empty(),
            "session creation must not start a container"
        );

        let first = session
            .run(
                &strings(&["sh", "-c", "echo one"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(first.success, "{first:?}");
        assert_eq!(first.stdout, "one\n");

        let second = session
            .run(
                &strings(&["sh", "-c", "echo two"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(second.success, "{second:?}");
        assert_eq!(second.stdout, "two\n");

        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        let execs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "exec").collect();
        let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
        assert_eq!(runs.len(), 1, "{calls:?}");
        assert_eq!(execs.len(), 2, "{calls:?}");
        assert!(removes.is_empty(), "{calls:?}");

        let start = runs[0];
        assert!(start.contains(&"--rm".to_string()), "{start:?}");
        assert!(start.contains(&"-d".to_string()), "{start:?}");
        assert!(
            start
                .windows(2)
                .any(|pair| pair == ["--label", "minion-maintainer=1"]),
            "{start:?}"
        );
        let name_index = start.iter().position(|a| a == "--name").unwrap();
        let name = start[name_index + 1].clone();
        assert!(name.starts_with("minion-owner-repo-1-"), "{name}");
        assert_eq!(start.last().unwrap(), "while :; do sleep 3600; done");
        assert!(start.iter().any(|a| a == "sh"), "{start:?}");

        for exec in &execs {
            assert_eq!(exec[1], "-w");
            assert_eq!(exec[2], "/work");
            assert_eq!(exec[3], name, "both calls must use the same container");
            assert_eq!(exec[4], "sh");
        }

        // finish removes the container once and is idempotent.
        session.finish().await;
        session.finish().await;
        let calls = runtime_calls(&log);
        let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
        assert_eq!(removes.len(), 1, "{calls:?}");
        assert_eq!(removes[0], &strings(&["rm", "-f", &name]));
        assert_eq!(
            calls.iter().filter(|c| c[0] == "run").count(),
            1,
            "finish must not start anything"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_session_forwards_stdin_with_exec_dash_i() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("runtime.log");
        let fail = tmp.path().join("fail-start");
        let runtime = fake_runtime(tmp.path(), &log, &fail);
        let sandbox = Sandbox::new(&container_config(&runtime), &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let out = session
            .run(
                &strings(&["sh", "-c", "cat"]),
                Some("abc"),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "abc");

        let calls = runtime_calls(&log);
        let exec = calls.iter().find(|c| c[0] == "exec").unwrap();
        assert_eq!(exec[1], "-i", "{exec:?}");
        session.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_session_timeout_removes_the_container_and_restarts_next_time() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("runtime.log");
        let fail = tmp.path().join("fail-start");
        let runtime = fake_runtime(tmp.path(), &log, &fail);
        let sandbox = Sandbox::new(&container_config(&runtime), &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let started = Instant::now();
        let out = session
            .run(
                &strings(&["sh", "-c", "exec sleep 5"]),
                None,
                Duration::from_millis(200),
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(out.timed_out, "{out:?}");
        assert!(!out.success, "{out:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "timed out run took {elapsed:?}"
        );

        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
        assert_eq!(runs.len(), 1, "{calls:?}");
        assert_eq!(removes.len(), 1, "{calls:?}");
        let first_name = runs[0][runs[0].iter().position(|a| a == "--name").unwrap() + 1].clone();
        assert_eq!(removes[0], &strings(&["rm", "-f", &first_name]));

        // The next command starts a fresh container with a new name.
        let out = session
            .run(
                &strings(&["sh", "-c", "echo back"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "back\n");

        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        let execs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "exec").collect();
        assert_eq!(runs.len(), 2, "{calls:?}");
        assert_eq!(execs.len(), 2, "{calls:?}");
        let second_name = runs[1][runs[1].iter().position(|a| a == "--name").unwrap() + 1].clone();
        assert_ne!(first_name, second_name, "names must not be reused");
        assert_eq!(execs[1][3], second_name);
        assert_eq!(
            calls.iter().filter(|c| c[0] == "rm").count(),
            1,
            "no rm yet: the fresh container is still running"
        );

        session.finish().await;
        let calls = runtime_calls(&log);
        let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
        assert_eq!(removes.len(), 2, "{calls:?}");
        assert_eq!(removes[1], &strings(&["rm", "-f", &second_name]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_session_start_failure_reports_stderr_and_leaves_no_container() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("runtime.log");
        let fail = tmp.path().join("fail-start");
        std::fs::write(&fail, "stop").unwrap();
        let runtime = fake_runtime(tmp.path(), &log, &fail);
        let sandbox = Sandbox::new(&container_config(&runtime), &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = session
            .run(
                &strings(&["sh", "-c", "true"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("failed to start sandbox container"), "{text}");
        assert!(text.contains("image pull failed"), "{text}");
        assert!(text.contains("125"), "{text}");
        assert!(
            !text.contains("fake-container-id"),
            "container id on stdout must not be included: {text}"
        );

        // finish after a failed start does nothing; the next run retries the
        // start with a new name.
        session.finish().await;
        let calls = runtime_calls(&log);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0][0], "run");

        std::fs::remove_file(&fail).unwrap();
        let out = session
            .run(
                &strings(&["sh", "-c", "echo ok"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "ok\n");
        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        assert_eq!(runs.len(), 2, "{calls:?}");
        let first = runs[0][runs[0].iter().position(|a| a == "--name").unwrap() + 1].clone();
        let second = runs[1][runs[1].iter().position(|a| a == "--name").unwrap() + 1].clone();
        assert_ne!(first, second);
        session.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_session_finish_before_any_run_does_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("runtime.log");
        let fail = tmp.path().join("fail-start");
        let runtime = fake_runtime(tmp.path(), &log, &fail);
        let sandbox = Sandbox::new(&container_config(&runtime), &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        session.finish().await;
        assert!(runtime_calls(&log).is_empty());
    }

    #[tokio::test]
    async fn container_session_spawn_error_is_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SandboxConfig {
            backend: SandboxBackend::Container,
            image: Some("example/agent:1".to_string()),
            runtime: Some("/nonexistent/minion-no-such-runtime".to_string()),
            ..SandboxConfig::default()
        };
        let sandbox = Sandbox::new(&cfg, &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();
        let err = session
            .run(
                &strings(&["bash", "-lc", "true"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("/nonexistent/minion-no-such-runtime"),
            "{text}"
        );
        // finish after a failed start is a no-op and does not error.
        session.finish().await;
    }

    #[tokio::test]
    async fn host_session_delegates_to_one_shot_run_and_finish_is_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = host_sandbox();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let argv = strings(&["sh", "-c", "echo hello; echo err >&2; exit 3"]);
        let out = session
            .run(&argv, None, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(
            out,
            CommandOutput {
                exit_code: Some(3),
                success: false,
                timed_out: false,
                stdout: "hello\n".to_string(),
                stderr: "err\n".to_string(),
            }
        );

        let stdin_out = session
            .run(
                &strings(&["sh", "-c", "pwd; cat"]),
                Some("in"),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(stdin_out.success, "{stdin_out:?}");
        let expected = std::fs::canonicalize(tmp.path()).unwrap();
        let mut lines = stdin_out.stdout.lines();
        let printed = std::path::PathBuf::from(lines.next().unwrap());
        assert_eq!(std::fs::canonicalize(printed).unwrap(), expected);
        assert_eq!(lines.next(), Some("in"));

        let err = session
            .run(&[], None, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("must not be empty"), "{err:#}");

        session.finish().await;
        session.finish().await;
    }

    #[tokio::test]
    async fn custom_session_runs_the_wrapper_for_every_command_like_one_shot() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = SandboxConfig {
            backend: SandboxBackend::Custom,
            command: strings(&["sh", "-c", "echo wrapper; exec \"$@\"", "wrap"]),
            ..SandboxConfig::default()
        };
        let sandbox = Sandbox::new(&cfg, &[]).unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let argv = strings(&["sh", "-c", "echo inner; cat"]);
        let first = session
            .run(&argv, Some("from-stdin"), Duration::from_secs(10))
            .await
            .unwrap();
        assert!(first.success, "{first:?}");
        assert_eq!(first.stdout, "wrapper\ninner\nfrom-stdin");

        let second = session
            .run(
                &strings(&["sh", "-c", "echo again"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert!(second.success, "{second:?}");
        assert_eq!(second.stdout, "wrapper\nagain\n");

        session.finish().await;
    }
}
