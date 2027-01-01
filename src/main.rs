use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::bail;

use minion_maintainer::config::{self, AgentMode, Config};
use minion_maintainer::engine::Engine;
use minion_maintainer::github::Github;
use minion_maintainer::sandbox::Sandbox;
use minion_maintainer::state::StateStore;

const USAGE: &str = "\
Usage: minion-maintainer [--config PATH] run [--once] [--dry-run]
       minion-maintainer --help
       minion-maintainer --version

Commands:
  run             Run one pass (--once) or poll forever

Options:
  --config PATH   Path to the configuration file
                  (default: $XDG_CONFIG_HOME/minion-maintainer/config.toml,
                  or $HOME/.config/minion-maintainer/config.toml)
  --once          Run a single pass and exit
  --dry-run       List what would happen: no merges, no agent runs, no state
                  writes, and no workspace creation or sweeping
  --help          Show this help and exit
  --version       Show the version and exit
";

#[derive(Debug, PartialEq, Eq)]
enum Cli {
    Help,
    Version,
    Run {
        config: Option<PathBuf>,
        once: bool,
        dry_run: bool,
    },
}

fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut config = None;
    let mut once = false;
    let mut dry_run = false;
    let mut run = false;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--help" => return Ok(Cli::Help),
            "--version" => return Ok(Cli::Version),
            "--config" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("--config requires a path".to_string());
                };
                if config.is_some() {
                    return Err("--config may only be given once".to_string());
                }
                config = Some(PathBuf::from(value));
                index += 2;
                continue;
            }
            "run" => {
                if run {
                    return Err("unexpected argument 'run'".to_string());
                }
                run = true;
            }
            "--once" if run => once = true,
            "--dry-run" if run => dry_run = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        index += 1;
    }

    if !run {
        return Err("missing command 'run'".to_string());
    }
    Ok(Cli::Run {
        config,
        once,
        dry_run,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    // nosemgrep: rust.lang.security.args.args -- argv[0] is discarded by skip(1) and never trusted
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(Cli::Help) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Cli::Version) => {
            println!("minion-maintainer {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Cli::Run {
            config,
            once,
            dry_run,
        }) => run(config, once, dry_run).await,
        Err(message) => {
            eprintln!("minion-maintainer: {message}");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[allow(deprecated)]
fn install_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn read_token(name: &str) -> anyhow::Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => bail!("environment variable {name} is not set or empty"),
    }
}

/// The model API key is only needed for the built-in host agent, and never in
/// a dry run (which does not call the model). It is read here and kept in
/// memory; it is never added to the sandbox environment.
fn read_model_api_key(cfg: &Config, dry_run: bool) -> anyhow::Result<Option<String>> {
    if !dry_run && cfg.agent.enabled && cfg.agent.mode == AgentMode::Host {
        Ok(Some(read_token(&cfg.agent.api_key_env)?))
    } else {
        Ok(None)
    }
}

/// The container sandbox only sees `agent.env` names, and never the variable
/// holding the GitHub token, even when it is listed there. In host mode the
/// model API key variable is excluded too, so the key never enters the sandbox.
fn sandbox_env_allowlist(
    env: &[String],
    token_env: &str,
    model_api_key_env: Option<&str>,
) -> Vec<String> {
    env.iter()
        .filter(|name| name.as_str() != token_env && model_api_key_env != Some(name.as_str()))
        .cloned()
        .collect()
}

fn build_engine(config_path: Option<PathBuf>, dry_run: bool) -> anyhow::Result<(Engine, Duration)> {
    let path = match config_path {
        Some(path) => path,
        None => config::default_config_path()?,
    };
    let cfg = Config::load(&path)?;
    let token = read_token(&cfg.github.token_env)?;
    let model_api_key = read_model_api_key(&cfg, dry_run)?;
    let state = StateStore::open(&cfg.resolved_state_dir())?;
    let model_api_key_env = (cfg.agent.enabled && cfg.agent.mode == AgentMode::Host)
        .then_some(cfg.agent.api_key_env.as_str());
    let allowlist = sandbox_env_allowlist(&cfg.agent.env, &cfg.github.token_env, model_api_key_env);
    let sandbox = Sandbox::new(&cfg.sandbox, &allowlist)?;
    let gh = Github::new(&cfg.github.api_url, token.clone())?;
    let poll_interval = Duration::from_secs(cfg.poll_interval_secs);
    let engine = Engine::new(cfg, gh, state, sandbox, token, model_api_key, dry_run);
    Ok((engine, poll_interval))
}

async fn run(config_path: Option<PathBuf>, once: bool, dry_run: bool) -> ExitCode {
    install_rustls_provider();

    let (mut engine, poll_interval) = match build_engine(config_path, dry_run) {
        Ok(built) => built,
        Err(err) => {
            eprintln!("minion-maintainer: {err:#}");
            return ExitCode::from(2);
        }
    };

    if once {
        return match engine.run_once().await {
            Ok(_) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("minion-maintainer: {err:#}");
                ExitCode::from(1)
            }
        };
    }

    let mut shutdown = match Shutdown::new() {
        Ok(shutdown) => shutdown,
        Err(err) => {
            eprintln!("minion-maintainer: failed to set up signal handling: {err}");
            return ExitCode::from(1);
        }
    };

    loop {
        if let Err(err) = engine.run_once().await {
            eprintln!("minion-maintainer: {err:#}");
        }
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            _ = shutdown.wait() => break,
        }
    }

    println!("minion-maintainer: stopped");
    ExitCode::SUCCESS
}

/// Waits for SIGINT (Ctrl-C) or SIGTERM. On unix both listeners are installed
/// when this is created, before the first pass, so a stop signal that arrives
/// during a pass is handled cleanly as soon as the pass finishes, and
/// `systemctl stop` exits with 0.
struct Shutdown {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn new() -> std::io::Result<Shutdown> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Shutdown {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Shutdown {})
        }
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => {}
                _ = self.terminate.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_env_allowlist_never_includes_the_token_variable() {
        let env = vec![
            "ANTHROPIC_API_KEY".to_string(),
            "GITHUB_TOKEN".to_string(),
            "EXTRA".to_string(),
        ];
        assert_eq!(
            sandbox_env_allowlist(&env, "GITHUB_TOKEN", None),
            vec!["ANTHROPIC_API_KEY".to_string(), "EXTRA".to_string()]
        );
        assert!(
            sandbox_env_allowlist(&env, "OTHER_TOKEN", None).contains(&"GITHUB_TOKEN".to_string())
        );
        assert!(sandbox_env_allowlist(&[], "GITHUB_TOKEN", None).is_empty());
    }

    #[test]
    fn sandbox_env_allowlist_excludes_the_model_api_key_variable_in_host_mode() {
        let env = vec![
            "ANTHROPIC_API_KEY".to_string(),
            "OPENROUTER_API_KEY".to_string(),
            "EXTRA".to_string(),
        ];
        assert_eq!(
            sandbox_env_allowlist(&env, "GITHUB_TOKEN", Some("OPENROUTER_API_KEY")),
            vec!["ANTHROPIC_API_KEY".to_string(), "EXTRA".to_string()]
        );
        assert_eq!(
            sandbox_env_allowlist(&env, "GITHUB_TOKEN", Some("MY_MODEL_KEY")),
            env
        );
    }
}
