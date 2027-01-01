//! Sandbox execution in microsandbox microVMs.
//!
//! Every agent attempt gets its own microVM (`SandboxSession`) created from the
//! configured OCI image with the workspace bind-mounted at `/work`. All `bash`
//! tool calls and the verification command of that attempt run in the same
//! VM, so installed packages persist across calls within the attempt. The
//! GitHub token and the model API key stay on the host: the VM only sees what
//! its image contains.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use microsandbox::{MicrosandboxError, Sandbox as MicroVm, validate_sandbox_name};

use crate::config::SandboxConfig;

/// Where the workspace is mounted inside the microVM.
pub const GUEST_WORKDIR: &str = "/work";

/// Prefix shared by every sandbox this process creates; keeps names easy to
/// spot in `msb ls` and keeps them from colliding with other tools' sandboxes.
const SANDBOX_NAME_PREFIX: &str = "minion";

static NEXT_SANDBOX_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Captured result of one command executed in the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    /// A `CommandOutput` for a command that timed out: no exit code, no
    /// success, and no captured output.
    pub fn timed_out() -> CommandOutput {
        CommandOutput {
            exit_code: None,
            success: false,
            timed_out: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// Microsandbox microVM sandbox: configuration only. Each call to
/// [`Sandbox::session`] boots a fresh microVM.
#[derive(Debug, Clone)]
pub struct Sandbox {
    config: SandboxConfig,
}

impl Sandbox {
    pub fn new(cfg: &SandboxConfig) -> Result<Sandbox> {
        ensure!(
            !cfg.image.trim().is_empty(),
            "sandbox.image must not be blank (an OCI image reference the microVM boots)"
        );
        if let Some(cpus) = cfg.cpus {
            ensure!(cpus >= 1, "sandbox.cpus must be at least 1");
        }
        if let Some(memory_mib) = cfg.memory_mib {
            ensure!(memory_mib >= 1, "sandbox.memory_mib must be at least 1");
        }
        Ok(Sandbox {
            config: cfg.clone(),
        })
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// Boots one microVM for an attempt with `workdir` bind-mounted at
    /// [`GUEST_WORKDIR`]. `name` must be a valid microsandbox sandbox name;
    /// existing sandboxes with that name are replaced so a stale one never
    /// collides.
    pub async fn session(&self, workdir: &Path, name: &str) -> Result<SandboxSession> {
        validate_session_name(name)?;
        let workdir = std::path::absolute(workdir)
            .with_context(|| format!("failed to resolve workspace path {}", workdir.display()))?;
        let mut builder = MicroVm::builder(name)
            .image(self.config.image.trim())
            .workdir(GUEST_WORKDIR)
            .volume(GUEST_WORKDIR, |m| m.bind(&workdir))
            // Git in the VM runs as root against a bind mount owned by the
            // host user, which git would otherwise refuse as dubious ownership.
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.directory")
            .env("GIT_CONFIG_VALUE_0", "*")
            .ephemeral(true)
            .replace();
        if let Some(cpus) = self.config.cpus {
            builder = builder.cpus(cpus);
        }
        if let Some(memory_mib) = self.config.memory_mib {
            builder = builder.memory(memory_mib);
        }
        let vm = builder.create().await.with_context(|| {
            format!(
                "failed to boot microVM {name} from image {}",
                self.config.image
            )
        })?;
        Ok(SandboxSession {
            vm,
            name: name.to_string(),
            workdir,
            finished: false,
        })
    }
}

/// One microVM bound to one workspace. All commands run with `/work` as the
/// working directory.
pub struct SandboxSession {
    vm: MicroVm,
    name: String,
    workdir: PathBuf,
    finished: bool,
}

impl SandboxSession {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Host path of the workspace bound at [`GUEST_WORKDIR`].
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Runs `argv` inside the VM with the workspace as the working directory.
    /// `argv[0]` is the program; it is not run through a shell. `stdin` is fed
    /// to the command when given, and a command that runs longer than `timeout`
    /// is killed and reported as `timed_out`.
    pub async fn run(
        &mut self,
        argv: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        ensure!(!argv.is_empty(), "sandbox command must not be empty");
        let program = argv[0].clone();
        let args = argv[1..].to_vec();
        let stdin_bytes = stdin.map(|text| text.as_bytes().to_vec());
        let result = self
            .vm
            .exec_with(program.clone(), |mut options| {
                options = options.args(args).cwd(GUEST_WORKDIR).timeout(timeout);
                if let Some(bytes) = stdin_bytes {
                    options = options.stdin_bytes(bytes);
                }
                options
            })
            .await;
        match result {
            Ok(out) => {
                let status = out.status();
                Ok(CommandOutput {
                    exit_code: Some(status.code),
                    success: status.success,
                    timed_out: false,
                    stdout: String::from_utf8_lossy(out.stdout_bytes()).into_owned(),
                    stderr: String::from_utf8_lossy(out.stderr_bytes()).into_owned(),
                })
            }
            Err(MicrosandboxError::ExecTimeout(_)) => Ok(CommandOutput::timed_out()),
            Err(error) => Err(anyhow!("failed to run {program:?} in the microVM: {error}")),
        }
    }

    /// Stops and removes the VM. Idempotent and best-effort: errors (including
    /// a VM that was already removed) are ignored, and calling it more than
    /// once is a no-op.
    pub async fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Err(error) = self.vm.stop().await {
            eprintln!("sandbox: stopping microVM {} failed: {error}", self.name);
        }
        match self.vm.destroy().await {
            Ok(()) => {}
            Err(MicrosandboxError::SandboxNotFound(_)) => {}
            Err(error) => eprintln!("sandbox: removing microVM {} failed: {error}", self.name),
        }
    }
}

/// An executor for agent commands: a real microVM session, or in unit tests a
/// scripted fake that records calls and returns canned results.
pub enum Executor<'a> {
    Session(&'a mut SandboxSession),
    #[cfg(test)]
    Scripted(&'a mut ScriptedExecutor),
}

impl Executor<'_> {
    pub async fn run(
        &mut self,
        argv: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        match self {
            Executor::Session(session) => session.run(argv, stdin, timeout).await,
            #[cfg(test)]
            Executor::Scripted(scripted) => scripted.run(argv, stdin, timeout),
        }
    }
}

/// Generates the next unique sandbox name for this process for an agent
/// attempt. Names look like `minion-<pid>-<seq>`, are valid microsandbox
/// sandbox names, and are short enough for the 128-byte limit even with the
/// longest pid.
pub fn next_sandbox_name() -> String {
    let seq = NEXT_SANDBOX_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    attempt_sandbox_name(std::process::id(), seq)
}

/// Deterministic sandbox name for an attempt.
pub fn attempt_sandbox_name(pid: u32, seq: u64) -> String {
    format!("{SANDBOX_NAME_PREFIX}-{pid}-{seq}")
}

fn validate_session_name(name: &str) -> Result<()> {
    validate_sandbox_name(name).map_err(|error| anyhow!("invalid sandbox name {name:?}: {error}"))
}

#[cfg(test)]
type ScriptedHandler =
    Box<dyn FnMut(&[String], Option<&str>, Duration) -> Result<CommandOutput, String>>;

#[cfg(test)]
pub struct ScriptedExecutor {
    calls: Vec<(Vec<String>, Option<String>, Duration)>,
    handle: ScriptedHandler,
}

#[cfg(test)]
impl ScriptedExecutor {
    /// A test executor driven by `handle`, which receives the argv, stdin, and
    /// timeout of every call and returns the canned result or an error message.
    pub fn new(
        handle: impl FnMut(&[String], Option<&str>, Duration) -> Result<CommandOutput, String> + 'static,
    ) -> ScriptedExecutor {
        ScriptedExecutor {
            calls: Vec::new(),
            handle: Box::new(handle),
        }
    }

    pub fn calls(&self) -> &[(Vec<String>, Option<String>, Duration)] {
        &self.calls
    }

    fn run(
        &mut self,
        argv: &[String],
        stdin: Option<&str>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        self.calls
            .push((argv.to_vec(), stdin.map(str::to_string), timeout));
        (self.handle)(argv, stdin, timeout).map_err(|message| anyhow!("{message}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxConfig;

    /// A tiny image with a shell but no bash: used only for calls that never
    /// need to run (name validation, empty argv).
    const TEST_IMAGE: &str = "alpine";

    fn sandbox_cfg() -> SandboxConfig {
        SandboxConfig {
            image: TEST_IMAGE.to_string(),
            cpus: Some(1),
            memory_mib: Some(256),
        }
    }

    #[test]
    fn new_rejects_blank_image_and_zero_resources() {
        assert!(Sandbox::new(&SandboxConfig::default()).is_err());

        let blank = SandboxConfig {
            image: "  ".to_string(),
            ..SandboxConfig::default()
        };
        assert!(Sandbox::new(&blank).is_err());

        let no_cpus = SandboxConfig {
            cpus: Some(0),
            ..sandbox_cfg()
        };
        assert!(Sandbox::new(&no_cpus).is_err());

        let no_memory = SandboxConfig {
            memory_mib: Some(0),
            ..sandbox_cfg()
        };
        assert!(Sandbox::new(&no_memory).is_err());

        assert!(Sandbox::new(&sandbox_cfg()).is_ok());
    }

    #[test]
    fn sandbox_names_follow_the_microsandbox_rules() {
        let first = attempt_sandbox_name(1234, 0);
        assert_eq!(first, "minion-1234-0");
        assert_eq!(
            attempt_sandbox_name(u32::MAX, u64::MAX),
            "minion-4294967295-18446744073709551615"
        );
        for (pid, seq) in [(0, 0), (1, 1), (1234, 0), (u32::MAX, u64::MAX)] {
            let name = attempt_sandbox_name(pid, seq);
            assert!(validate_session_name(&name).is_ok(), "{name}");
            assert!(
                name.len() <= microsandbox::MAX_SANDBOX_NAME_BYTES,
                "{name} is too long"
            );
        }
        assert_ne!(next_sandbox_name(), next_sandbox_name());
        assert!(validate_session_name(&next_sandbox_name()).is_ok());
    }

    #[test]
    fn invalid_sandbox_names_are_rejected() {
        for bad in [
            "",
            "-leading",
            ".leading",
            "has space",
            "has/slash",
            &"a".repeat(129),
        ] {
            assert!(
                validate_session_name(bad).is_err(),
                "{bad:?} should be invalid"
            );
        }
        for good in ["minion-1-0", "a", "A.b-c_d"] {
            assert!(
                validate_session_name(good).is_ok(),
                "{good:?} should be valid"
            );
        }
    }

    #[tokio::test]
    async fn session_rejects_an_invalid_name_before_booting() {
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let err = sandbox
            .session(Path::new("."), "bad name!")
            .await
            .err()
            .expect("invalid name must be rejected");
        assert!(
            format!("{err:#}").contains("invalid sandbox name"),
            "{err:#}"
        );
    }

    #[test]
    fn timed_out_output_has_no_code_or_output() {
        assert_eq!(
            CommandOutput::timed_out(),
            CommandOutput {
                exit_code: None,
                success: false,
                timed_out: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        );
    }

    #[test]
    fn scripted_executor_records_calls_and_answers_in_order() {
        let mut replies = vec![
            Ok(CommandOutput {
                exit_code: Some(0),
                success: true,
                timed_out: false,
                stdout: "first".to_string(),
                stderr: String::new(),
            }),
            Err("boom".to_string()),
        ]
        .into_iter();
        let mut scripted = ScriptedExecutor::new(move |argv, _, _| {
            replies.next().unwrap_or_else(|| {
                Ok(CommandOutput {
                    exit_code: Some(0),
                    success: true,
                    timed_out: false,
                    stdout: argv.join(" "),
                    stderr: String::new(),
                })
            })
        });
        let argv = vec!["echo".to_string(), "hi".to_string()];
        let first = scripted.run(&argv, None, Duration::from_secs(1)).unwrap();
        assert_eq!(first.stdout, "first");
        let second = scripted
            .run(&argv, Some("in"), Duration::from_secs(2))
            .unwrap_err();
        assert!(format!("{second:#}").contains("boom"));
        let third = scripted.run(&argv, None, Duration::from_secs(3)).unwrap();
        assert_eq!(third.stdout, "echo hi");
        assert_eq!(scripted.calls().len(), 3);
        assert_eq!(scripted.calls()[1].1.as_deref(), Some("in"));
        assert_eq!(scripted.calls()[2].2, Duration::from_secs(3));
    }

    // -----------------------------------------------------------------------
    // VM-backed tests: these need KVM and the microsandbox runtime (msb and
    // libkrunfw) on the host. Run with:
    //   sg kvm -c 'cargo test --locked --all-targets -- --ignored'
    // -----------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "requires KVM and a microsandbox runtime"]
    async fn vm_captures_stdout_stderr_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let mut session = sandbox
            .session(tmp.path(), "minion-test-exit")
            .await
            .unwrap();
        let argv = strings(&["sh", "-c", "echo hello; echo err >&2; exit 3"]);
        let out = session
            .run(&argv, None, Duration::from_secs(30))
            .await
            .unwrap();
        session.finish().await;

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
    #[ignore = "requires KVM and a microsandbox runtime"]
    async fn vm_runs_in_workdir_and_sees_bind_mount() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("host.txt"), "from host\n").unwrap();
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let mut session = sandbox
            .session(tmp.path(), "minion-test-workdir")
            .await
            .unwrap();
        let argv = strings(&["sh", "-c", "pwd; cat host.txt; echo made > guest.txt"]);
        let out = session
            .run(&argv, None, Duration::from_secs(30))
            .await
            .unwrap();
        session.finish().await;

        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "/work\nfrom host\n");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("guest.txt")).unwrap(),
            "made\n"
        );
        assert_eq!(
            session.workdir(),
            std::fs::canonicalize(tmp.path()).unwrap()
        );
    }

    #[tokio::test]
    #[ignore = "requires KVM and a microsandbox runtime"]
    async fn vm_delivers_stdin_and_reports_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let mut session = sandbox
            .session(tmp.path(), "minion-test-stdin")
            .await
            .unwrap();

        let out = session
            .run(&strings(&["cat"]), Some("abc"), Duration::from_secs(30))
            .await
            .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "abc");

        let started = std::time::Instant::now();
        let out = session
            .run(
                &strings(&["sh", "-c", "sleep 5"]),
                None,
                Duration::from_millis(200),
            )
            .await
            .unwrap();
        assert!(out.timed_out, "{out:?}");
        assert!(!out.success, "{out:?}");
        assert!(out.exit_code.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timed out run took {:?}",
            started.elapsed()
        );
        session.finish().await;
        // finish is idempotent.
        session.finish().await;
    }

    #[tokio::test]
    #[ignore = "requires KVM and a microsandbox runtime"]
    async fn vm_empty_argv_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let mut session = sandbox
            .session(tmp.path(), "minion-test-empty")
            .await
            .unwrap();
        let err = session
            .run(&[], None, Duration::from_secs(10))
            .await
            .unwrap_err();
        session.finish().await;
        assert!(format!("{err:#}").contains("must not be empty"), "{err:#}");
    }

    #[tokio::test]
    #[ignore = "requires KVM and a microsandbox runtime"]
    async fn vm_unknown_program_is_an_error_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(&sandbox_cfg()).unwrap();
        let mut session = sandbox
            .session(tmp.path(), "minion-test-missing")
            .await
            .unwrap();
        let err = session
            .run(
                &strings(&["minion-maintainer-no-such-program"]),
                None,
                Duration::from_secs(10),
            )
            .await
            .unwrap_err();
        session.finish().await;
        let message = format!("{err:#}");
        assert!(
            message.contains("minion-maintainer-no-such-program"),
            "{message}"
        );
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }
}
