// `agent`, `config`, `github`, `policy`, `prompt`, `sandbox`, `state`, and
// `workspace` are unit-tested here; later steps wire them into the engine.
#[allow(dead_code)]
mod agent;
#[allow(dead_code)]
mod config;
#[allow(dead_code)]
mod github;
#[allow(dead_code)]
mod policy;
#[allow(dead_code)]
mod prompt;
#[allow(dead_code)]
mod sandbox;
#[allow(dead_code)]
mod state;
#[allow(dead_code)]
mod workspace;

use std::path::PathBuf;
use std::process::ExitCode;

use config::Config;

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
  --dry-run       Show what would happen without merging, running the agent, or writing state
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

fn main() -> ExitCode {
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
        }) => run(config, once, dry_run),
        Err(message) => {
            eprintln!("minion-maintainer: {message}");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run(config_path: Option<PathBuf>, once: bool, dry_run: bool) -> ExitCode {
    // Parsed now; the engine consumes these when it is wired in.
    let _ = (once, dry_run);

    let path = match config_path {
        Some(path) => path,
        None => match config::default_config_path() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("minion-maintainer: {err:#}");
                return ExitCode::from(2);
            }
        },
    };

    match Config::load(&path) {
        Ok(_config) => {
            println!(
                "configuration loaded from {}; engine not implemented yet",
                path.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("minion-maintainer: {err:#}");
            ExitCode::from(2)
        }
    }
}
