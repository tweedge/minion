use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MINIMAL_CONFIG: &str =
    "[github]\nowners = [\"tweedge\"]\n[sandbox]\nimage = \"buildpack-deps:bookworm-scm\"\n";

/// A valid config whose API endpoint refuses connections immediately, so the
/// first pass fails at repository resolution without touching the network.
const UNREACHABLE_CONFIG: &str = r#"poll_interval_secs = 1
state_dir = "state"

[github]
token_env = "MINION_TEST_TOKEN"
api_url = "http://127.0.0.1:1"
owners = ["tweedge"]
trusted_authors = ["tweedge"]

[auto_merge]
enabled = true

[agent]
enabled = true
model = "test/model"

[sandbox]
image = "buildpack-deps:bookworm-scm"
"#;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_minion-maintainer"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_config(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(&path, text).unwrap();
    path
}

fn assert_missing_token(output: &Output, env_name: &str) {
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(output));
    assert!(stdout(output).is_empty(), "stdout: {}", stdout(output));
    let err = stderr(output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    let expected = format!("environment variable {env_name} is not set or empty");
    assert!(err.contains(&expected), "stderr: {err}");
}

fn assert_repository_resolution_failed(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
    assert!(stdout(output).is_empty(), "stdout: {}", stdout(output));
    let err = stderr(output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(
        err.contains("failed to resolve repositories"),
        "stderr: {err}"
    );
}

#[test]
fn help_exits_zero_and_prints_usage() {
    let output = bin().arg("--help").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let out = stdout(&output);
    assert!(out.contains("Usage: minion-maintainer"), "stdout: {out}");
    assert!(out.contains("--config PATH"), "stdout: {out}");
    assert!(out.contains("--once"), "stdout: {out}");
    assert!(out.contains("--dry-run"), "stdout: {out}");
    assert!(out.contains("no merges"), "stdout: {out}");
    assert!(out.contains("no agent runs"), "stdout: {out}");
    assert!(out.contains("no state"), "stdout: {out}");
    assert!(stderr(&output).is_empty());
}

#[test]
fn version_exits_zero_and_prints_version() {
    let output = bin().arg("--version").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output).trim(),
        format!("minion-maintainer {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(stderr(&output).is_empty());
}

#[test]
fn no_args_exits_two_with_usage_on_stderr() {
    let output = bin().output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).is_empty());
    let err = stderr(&output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(err.contains("Usage: minion-maintainer"), "stderr: {err}");
}

#[test]
fn unknown_argument_exits_two_with_usage_on_stderr() {
    for args in [
        vec!["--bogus"],
        vec!["frobnicate"],
        vec!["run", "--bogus"],
        vec!["--once", "run"],
        vec!["run", "extra"],
    ] {
        let output = bin().args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "args: {args:?}");
        assert!(stdout(&output).is_empty(), "args: {args:?}");
        let err = stderr(&output);
        assert!(
            err.starts_with("minion-maintainer: "),
            "args: {args:?}: {err}"
        );
        assert!(
            err.contains("Usage: minion-maintainer"),
            "args: {args:?}: {err}"
        );
    }
}

#[test]
fn config_without_path_exits_two() {
    let output = bin().arg("--config").output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(err.contains("--config"), "stderr: {err}");
    assert!(err.contains("Usage: minion-maintainer"), "stderr: {err}");
}

#[test]
fn run_once_with_missing_config_exits_two_naming_the_problem() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");

    let output = bin()
        .arg("--config")
        .arg(&missing)
        .arg("run")
        .arg("--once")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).is_empty());
    let err = stderr(&output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(err.contains("failed to read config"), "stderr: {err}");
    assert!(err.contains("missing.toml"), "stderr: {err}");
}

#[test]
fn invalid_config_exits_two_with_error_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "poll_interval_secs = 30\n").unwrap();

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).is_empty());
    let err = stderr(&output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(err.contains("github.owners"), "stderr: {err}");
    assert!(err.contains("config.toml"), "stderr: {err}");
}

#[test]
fn run_once_with_missing_token_exits_two_naming_the_env_var() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        "state_dir = \"state\"\n[github]\nowners = [\"tweedge\"]\ntoken_env = \"MINION_TEST_TOKEN\"\n[sandbox]\nimage = \"buildpack-deps:bookworm-scm\"\n",
    );

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .env_remove("MINION_TEST_TOKEN")
        .output()
        .unwrap();
    assert_missing_token(&output, "MINION_TEST_TOKEN");
    // The token is read before startup creates the state directory.
    assert!(!dir.path().join("state").exists());
}

#[test]
fn run_once_with_empty_or_blank_token_exits_two() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        "[github]\nowners = [\"tweedge\"]\ntoken_env = \"MINION_TEST_TOKEN\"\n[sandbox]\nimage = \"buildpack-deps:bookworm-scm\"\n",
    );

    for value in ["", "   "] {
        let output = bin()
            .arg("--config")
            .arg(&path)
            .arg("run")
            .arg("--once")
            .env("MINION_TEST_TOKEN", value)
            .output()
            .unwrap();
        assert_missing_token(&output, "MINION_TEST_TOKEN");
    }
}

#[test]
fn dry_run_once_with_unreachable_api_exits_one_after_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), UNREACHABLE_CONFIG);

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--dry-run")
        .arg("--once")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    assert_repository_resolution_failed(&output);
    // Dry-run startup leaves state and workspace artifacts alone.
    assert!(!dir.path().join("state/state.json").exists());
    assert!(!dir.path().join("state/work").exists());
}

#[test]
fn config_after_run_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), UNREACHABLE_CONFIG);

    let output = bin()
        .arg("run")
        .arg("--config")
        .arg(&path)
        .arg("--once")
        .arg("--dry-run")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    assert_repository_resolution_failed(&output);
}

#[test]
fn default_config_path_uses_xdg_config_home() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("minion-maintainer");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), MINIMAL_CONFIG).unwrap();

    let output = bin()
        .arg("run")
        .arg("--once")
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("HOME")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    // Reaching the token check proves the config was loaded from XDG_CONFIG_HOME.
    assert_missing_token(&output, "GITHUB_TOKEN");
}

#[test]
fn default_config_path_falls_back_to_home() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join(".config/minion-maintainer");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), MINIMAL_CONFIG).unwrap();

    let output = bin()
        .arg("run")
        .arg("--once")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", dir.path())
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    assert_missing_token(&output, "GITHUB_TOKEN");
}

#[test]
fn missing_config_path_environment_exits_two() {
    let output = bin()
        .arg("run")
        .arg("--once")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("HOME")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(err.contains("XDG_CONFIG_HOME"), "stderr: {err}");
    assert!(err.contains("HOME"), "stderr: {err}");
}

#[cfg(unix)]
#[test]
fn polling_loop_logs_pass_errors_and_stops_cleanly_on_signal() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;

    for signal in ["TERM", "INT"] {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), UNREACHABLE_CONFIG);

        let mut child = bin()
            .arg("run")
            .arg("--config")
            .arg(&path)
            .arg("--dry-run")
            .env("MINION_TEST_TOKEN", "test-token")
            .env_remove("GITHUB_TOKEN")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stderr_pipe = BufReader::new(child.stderr.take().unwrap());
        let mut first_error = String::new();
        stderr_pipe.read_line(&mut first_error).unwrap();
        assert!(
            first_error.contains("minion-maintainer: failed to resolve repositories"),
            "{signal}: {first_error}"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "{signal}: a pass error must not end the polling loop"
        );

        let kill_status = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert!(kill_status.success(), "{signal}: kill failed");

        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{signal}: stdout={} stderr={}",
            stdout(&output),
            stderr(&output)
        );
        let out = stdout(&output);
        assert!(
            out.contains("minion-maintainer: stopped"),
            "{signal}: {out}"
        );

        let mut rest = String::new();
        stderr_pipe.read_to_string(&mut rest).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn signal_during_a_pass_stops_cleanly_after_the_pass() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::mpsc;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (accepted_tx, accepted_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        accepted_tx.send(()).unwrap();
        // Hold the request open until the test says to drop it.
        let _ = release_rx.recv();
        let _ = stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });

    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &UNREACHABLE_CONFIG.replace("http://127.0.0.1:1", &url),
    );

    let child = bin()
        .arg("run")
        .arg("--config")
        .arg(&path)
        .arg("--dry-run")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("GITHUB_TOKEN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    accepted_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let kill_status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(kill_status.success());
    // Let the pass finish; the already-delivered SIGTERM must end the loop
    // instead of sleeping for poll_interval_secs or starting another pass.
    release_tx.send(()).unwrap();
    server.join().unwrap();

    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("minion-maintainer: stopped"),
        "stdout={}",
        stdout(&output)
    );
    let err = stderr(&output);
    assert!(
        err.contains("minion-maintainer: failed to resolve repositories"),
        "stderr={err}"
    );
}

const AGENT_CONFIG: &str = r#"poll_interval_secs = 1
state_dir = "state"

[github]
token_env = "MINION_TEST_TOKEN"
api_url = "http://127.0.0.1:1"
owners = ["tweedge"]
trusted_authors = ["tweedge"]

[agent]
enabled = true
model = "test/model"
api_url = "http://127.0.0.1:1"

[sandbox]
image = "buildpack-deps:bookworm-scm"
"#;

#[test]
fn agent_with_missing_model_api_key_exits_two_naming_the_env_var() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), AGENT_CONFIG);

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(stdout(&output).is_empty(), "stdout: {}", stdout(&output));
    let err = stderr(&output);
    assert!(err.starts_with("minion-maintainer: "), "stderr: {err}");
    assert!(
        err.contains("environment variable OPENROUTER_API_KEY is not set or empty"),
        "stderr: {err}"
    );
    // The key is read before startup creates the state directory.
    assert!(!dir.path().join("state").exists());
}

#[test]
fn agent_with_blank_model_api_key_exits_two() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), AGENT_CONFIG);

    for value in ["", "   "] {
        let output = bin()
            .arg("--config")
            .arg(&path)
            .arg("run")
            .arg("--once")
            .env("MINION_TEST_TOKEN", "test-token")
            .env("OPENROUTER_API_KEY", value)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "value {value:?}: {}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(
            err.contains("environment variable OPENROUTER_API_KEY is not set or empty"),
            "value {value:?}: {err}"
        );
    }
}

#[test]
fn agent_uses_configured_api_key_env_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &AGENT_CONFIG.replace(
            "model = \"test/model\"\n",
            "model = \"test/model\"\napi_key_env = \"MINION_TEST_MODEL_KEY\"\n",
        ),
    );

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("MINION_TEST_MODEL_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("environment variable MINION_TEST_MODEL_KEY is not set or empty"),
        "stderr: {err}"
    );
}

#[test]
fn agent_with_model_api_key_reaches_repository_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), AGENT_CONFIG);

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .env("MINION_TEST_TOKEN", "test-token")
        .env("OPENROUTER_API_KEY", "test-model-key")
        .output()
        .unwrap();
    assert_repository_resolution_failed(&output);
}

#[test]
fn agent_dry_run_does_not_require_model_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), AGENT_CONFIG);

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .arg("--dry-run")
        .env("MINION_TEST_TOKEN", "test-token")
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .unwrap();
    assert_repository_resolution_failed(&output);
}

#[test]
fn agent_without_model_exits_two_naming_the_config_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &AGENT_CONFIG.replace("model = \"test/model\"\n", ""),
    );

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .env("MINION_TEST_TOKEN", "test-token")
        .env("OPENROUTER_API_KEY", "test-model-key")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("agent.model"), "stderr: {err}");
}

#[test]
fn missing_sandbox_image_exits_two_naming_the_config_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &AGENT_CONFIG.replace("[sandbox]\nimage = \"buildpack-deps:bookworm-scm\"\n", ""),
    );

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .arg("--dry-run")
        .env("MINION_TEST_TOKEN", "test-token")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(err.contains("sandbox.image"), "stderr: {err}");
}

#[test]
fn removed_agent_mode_and_sandbox_backend_are_rejected() {
    for (old_line, field) in [
        ("mode = \"host\"\n", "mode"),
        ("mode = \"external\"\n", "mode"),
        ("command = [\"opencode\"]\n", "command"),
        ("env = [\"EXTRA\"]\n", "env"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            &AGENT_CONFIG.replace(
                "model = \"test/model\"\n",
                &format!("model = \"test/model\"\n{old_line}"),
            ),
        );
        let output = bin()
            .arg("--config")
            .arg(&path)
            .arg("run")
            .arg("--once")
            .arg("--dry-run")
            .env("MINION_TEST_TOKEN", "test-token")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "line {old_line:?}: stderr: {}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(err.contains("unknown field"), "line {old_line:?}: {err}");
        assert!(err.contains(field), "line {old_line:?}: {err}");
    }

    for (old_line, field) in [
        ("backend = \"host\"\n", "backend"),
        ("backend = \"container\"\n", "backend"),
        ("backend = \"custom\"\n", "backend"),
        ("runtime = \"docker\"\n", "runtime"),
        ("extra_args = []\n", "extra_args"),
        ("command = [\"wrap\"]\n", "command"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            &AGENT_CONFIG.replace(
                "image = \"buildpack-deps:bookworm-scm\"\n",
                &format!("image = \"buildpack-deps:bookworm-scm\"\n{old_line}"),
            ),
        );
        let output = bin()
            .arg("--config")
            .arg(&path)
            .arg("run")
            .arg("--once")
            .arg("--dry-run")
            .env("MINION_TEST_TOKEN", "test-token")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "line {old_line:?}: stderr: {}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(err.contains("unknown field"), "line {old_line:?}: {err}");
        assert!(err.contains(field), "line {old_line:?}: {err}");
    }
}

#[test]
fn example_config_loads() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
    let cfg = minion_maintainer::config::Config::load(&path)
        .unwrap_or_else(|err| panic!("example config should load: {err:#}"));
    assert_eq!(cfg.github.owners, vec!["your-github-username".to_string()]);
}
