use std::path::Path;
use std::process::Stdio;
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

        let mut cmd = Command::new(&full[0]);
        cmd.args(&full[1..]);
        cmd.current_dir(workdir);
        Ok(cmd)
    }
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
}
