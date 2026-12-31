use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MINIMAL_CONFIG: &str = "[github]\nowners = [\"tweedge\"]\n";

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

#[test]
fn help_exits_zero_and_prints_usage() {
    let output = bin().arg("--help").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let out = stdout(&output);
    assert!(out.contains("Usage: minion-maintainer"), "stdout: {out}");
    assert!(out.contains("--config PATH"), "stdout: {out}");
    assert!(out.contains("--once"), "stdout: {out}");
    assert!(out.contains("--dry-run"), "stdout: {out}");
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
fn valid_minimal_config_with_config_before_run_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), MINIMAL_CONFIG);

    let output = bin()
        .arg("--config")
        .arg(&path)
        .arg("run")
        .arg("--once")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("not implemented yet"), "stdout: {out}");
    assert!(stderr(&output).is_empty());
}

#[test]
fn config_after_run_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(dir.path(), MINIMAL_CONFIG);

    let output = bin()
        .arg("run")
        .arg("--config")
        .arg(&path)
        .arg("--once")
        .arg("--dry-run")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("not implemented yet"), "stdout: {out}");
    assert!(stderr(&output).is_empty());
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
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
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
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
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
