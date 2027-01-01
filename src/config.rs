use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

const DEFAULT_POLL_INTERVAL_SECS: u64 = 300;
const DEFAULT_TOKEN_ENV: &str = "GITHUB_TOKEN";
const DEFAULT_API_URL: &str = "https://api.github.com";
const DEFAULT_GIT_BASE_URL: &str = "https://github.com";
const DEFAULT_MAX_ATTEMPTS: u32 = 2;
const DEFAULT_TIMEOUT_SECS: u64 = 1800;
const DEFAULT_API_KEY_ENV: &str = "OPENROUTER_API_KEY";
const DEFAULT_HOST_API_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_MAX_TURNS: u32 = 60;
const DEFAULT_BASH_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub poll_interval_secs: u64,
    pub state_dir: Option<PathBuf>,
    pub github: GithubConfig,
    pub auto_merge: AutoMergeConfig,
    pub agent: AgentConfig,
    pub sandbox: SandboxConfig,
    #[serde(skip)]
    pub config_dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            state_dir: None,
            github: GithubConfig::default(),
            auto_merge: AutoMergeConfig::default(),
            agent: AgentConfig::default(),
            sandbox: SandboxConfig::default(),
            config_dir: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GithubConfig {
    pub token_env: String,
    pub api_url: String,
    pub git_base_url: String,
    pub owners: Vec<String>,
    pub repositories: Vec<String>,
    pub exclude_repositories: Vec<String>,
    pub include_forks: bool,
    pub trusted_authors: Vec<String>,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            token_env: DEFAULT_TOKEN_ENV.to_string(),
            api_url: DEFAULT_API_URL.to_string(),
            git_base_url: DEFAULT_GIT_BASE_URL.to_string(),
            owners: Vec::new(),
            repositories: Vec::new(),
            exclude_repositories: Vec::new(),
            include_forks: false,
            trusted_authors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoMergeConfig {
    pub enabled: bool,
    pub authors: Vec<String>,
    pub require_all_checks: bool,
    pub max_changed_files: u32,
    pub merge_method: MergeMethod,
}

impl Default for AutoMergeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            authors: Vec::new(),
            require_all_checks: true,
            max_changed_files: 0,
            merge_method: MergeMethod::Squash,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    #[default]
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub enabled: bool,
    pub mode: AgentMode,
    pub trigger: AgentTrigger,
    pub command: Vec<String>,
    pub env: Vec<String>,
    pub instructions: Option<String>,
    pub instructions_file: Option<PathBuf>,
    pub max_attempts: u32,
    pub timeout_secs: u64,
    pub verify_command: Vec<String>,
    pub model: Option<String>,
    pub api_key_env: String,
    pub api_url: String,
    pub max_turns: u32,
    pub bash_timeout_secs: u64,
    pub max_cost_usd: Option<f64>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: AgentMode::External,
            trigger: AgentTrigger::CiFailed,
            command: default_agent_command(),
            env: Vec::new(),
            instructions: None,
            instructions_file: None,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            verify_command: Vec::new(),
            model: None,
            api_key_env: DEFAULT_API_KEY_ENV.to_string(),
            api_url: DEFAULT_HOST_API_URL.to_string(),
            max_turns: DEFAULT_MAX_TURNS,
            bash_timeout_secs: DEFAULT_BASH_TIMEOUT_SECS,
            max_cost_usd: None,
        }
    }
}

fn default_agent_command() -> Vec<String> {
    ["opencode", "run", "--auto", "{prompt}"]
        .into_iter()
        .map(String::from)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    #[default]
    External,
    Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTrigger {
    #[default]
    CiFailed,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub backend: SandboxBackend,
    pub image: Option<String>,
    pub runtime: Option<String>,
    pub extra_args: Vec<String>,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    #[default]
    Host,
    Container,
    Custom,
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
        config.config_dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        config
            .validate()
            .with_context(|| format!("invalid config {}", path.display()))?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.poll_interval_secs >= 1,
            "poll_interval_secs must be at least 1"
        );

        if self.github.owners.is_empty() && self.github.repositories.is_empty() {
            bail!("at least one of github.owners or github.repositories must be set");
        }
        for repo in &self.github.repositories {
            ensure!(
                is_repo_entry(repo),
                "github.repositories entry {repo:?} must be in \"owner/name\" form"
            );
        }
        for repo in &self.github.exclude_repositories {
            ensure!(
                is_repo_entry(repo),
                "github.exclude_repositories entry {repo:?} must be in \"owner/name\" form"
            );
        }

        if self.agent.enabled && self.agent.mode == AgentMode::External {
            ensure!(
                !self.agent.command.is_empty(),
                "agent.command must not be empty when agent.enabled is true"
            );
        }
        if self.agent.enabled && self.agent.mode == AgentMode::Host {
            ensure!(
                self.agent
                    .model
                    .as_deref()
                    .is_some_and(|model| !model.trim().is_empty()),
                "agent.model must not be blank when agent.enabled is true and agent.mode is \"host\""
            );
        }
        ensure!(
            !self.agent.api_key_env.trim().is_empty(),
            "agent.api_key_env must not be blank"
        );
        ensure!(
            !self.agent.api_url.trim().is_empty(),
            "agent.api_url must not be blank"
        );
        ensure!(
            !(self.agent.instructions.is_some() && self.agent.instructions_file.is_some()),
            "agent.instructions and agent.instructions_file cannot both be set"
        );
        if let Some(path) = self.resolved_instructions_file() {
            ensure!(
                path.exists(),
                "agent.instructions_file does not exist: {}",
                path.display()
            );
        }
        ensure!(
            self.agent.max_attempts >= 1,
            "agent.max_attempts must be at least 1"
        );
        ensure!(
            self.agent.timeout_secs >= 1,
            "agent.timeout_secs must be at least 1"
        );
        ensure!(
            self.agent.max_turns >= 1,
            "agent.max_turns must be at least 1"
        );
        ensure!(
            self.agent.bash_timeout_secs >= 1,
            "agent.bash_timeout_secs must be at least 1"
        );
        if let Some(limit) = self.agent.max_cost_usd {
            ensure!(
                limit.is_finite() && limit > 0.0,
                "agent.max_cost_usd must be a finite number greater than 0"
            );
        }

        match self.sandbox.backend {
            SandboxBackend::Host => {}
            SandboxBackend::Container => {
                ensure!(
                    self.sandbox
                        .image
                        .as_deref()
                        .is_some_and(|image| !image.trim().is_empty()),
                    "sandbox.image is required when sandbox.backend is \"container\""
                );
            }
            SandboxBackend::Custom => {
                ensure!(
                    !self.sandbox.command.is_empty(),
                    "sandbox.command must not be empty when sandbox.backend is \"custom\""
                );
            }
        }

        Ok(())
    }

    /// Authors eligible for auto-merge: `auto_merge.authors` when non-empty,
    /// otherwise `github.trusted_authors`.
    pub fn merge_authors(&self) -> &[String] {
        if self.auto_merge.authors.is_empty() {
            &self.github.trusted_authors
        } else {
            &self.auto_merge.authors
        }
    }

    pub fn resolved_state_dir(&self) -> PathBuf {
        match &self.state_dir {
            Some(dir) => resolve_path(dir, &self.config_dir, env_path("HOME").as_deref()),
            None => default_state_dir_from(
                env_path("XDG_STATE_HOME").as_deref(),
                env_path("HOME").as_deref(),
            ),
        }
    }

    pub fn resolved_instructions_file(&self) -> Option<PathBuf> {
        self.agent
            .instructions_file
            .as_deref()
            .map(|path| resolve_path(path, &self.config_dir, env_path("HOME").as_deref()))
    }
}

fn is_repo_entry(value: &str) -> bool {
    let mut parts = value.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !owner.chars().any(char::is_whitespace)
        && !name.chars().any(char::is_whitespace)
}

fn resolve_path(path: &Path, config_dir: &Path, home: Option<&Path>) -> PathBuf {
    if let (Some(home), Some(rest)) = (home, path.to_str().and_then(|p| p.strip_prefix("~/"))) {
        return home.join(rest);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        config_dir.join(path)
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn default_config_path() -> Result<PathBuf> {
    let xdg_config_home = env_path("XDG_CONFIG_HOME");
    let home = env_path("HOME");
    default_config_path_from(xdg_config_home.as_deref(), home.as_deref()).ok_or_else(|| {
        anyhow!(
            "cannot determine config path: XDG_CONFIG_HOME and HOME are unset; pass --config PATH"
        )
    })
}

fn default_config_path_from(
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home {
        return Some(dir.join("minion-maintainer").join("config.toml"));
    }
    home.map(|home| {
        home.join(".config")
            .join("minion-maintainer")
            .join("config.toml")
    })
}

fn default_state_dir_from(xdg_state_home: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let Some(dir) = xdg_state_home {
        return dir.join("minion-maintainer");
    }
    if let Some(home) = home {
        return home.join(".local").join("state").join("minion-maintainer");
    }
    PathBuf::from(".local")
        .join("state")
        .join("minion-maintainer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const MINIMAL: &str = "[github]\nowners = [\"tweedge\"]\n";

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn write_config(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, text).unwrap();
        path
    }

    fn load_ok(text: &str) -> (TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), text);
        let config = Config::load(&path).expect("config should load");
        (dir, config)
    }

    fn load_err(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), text);
        match Config::load(&path) {
            Ok(_) => panic!("expected an error for config:\n{text}"),
            Err(err) => format!("{err:#}"),
        }
    }

    #[test]
    fn defaults_apply_to_minimal_config() {
        let (dir, config) = load_ok(MINIMAL);

        assert_eq!(config.poll_interval_secs, 300);
        assert_eq!(config.state_dir, None);
        assert_eq!(config.github.token_env, "GITHUB_TOKEN");
        assert_eq!(config.github.api_url, "https://api.github.com");
        assert_eq!(config.github.git_base_url, "https://github.com");
        assert_eq!(config.github.owners, strings(&["tweedge"]));
        assert!(config.github.repositories.is_empty());
        assert!(config.github.exclude_repositories.is_empty());
        assert!(!config.github.include_forks);
        assert!(config.github.trusted_authors.is_empty());

        assert!(!config.auto_merge.enabled);
        assert!(config.auto_merge.authors.is_empty());
        assert!(config.auto_merge.require_all_checks);
        assert_eq!(config.auto_merge.max_changed_files, 0);
        assert_eq!(config.auto_merge.merge_method, MergeMethod::Squash);

        assert!(!config.agent.enabled);
        assert_eq!(config.agent.mode, AgentMode::External);
        assert_eq!(config.agent.trigger, AgentTrigger::CiFailed);
        assert_eq!(
            config.agent.command,
            strings(&["opencode", "run", "--auto", "{prompt}"])
        );
        assert!(config.agent.env.is_empty());
        assert_eq!(config.agent.instructions, None);
        assert_eq!(config.agent.instructions_file, None);
        assert_eq!(config.agent.max_attempts, 2);
        assert_eq!(config.agent.timeout_secs, 1800);
        assert!(config.agent.verify_command.is_empty());
        assert_eq!(config.agent.model, None);
        assert_eq!(config.agent.api_key_env, "OPENROUTER_API_KEY");
        assert_eq!(config.agent.api_url, "https://openrouter.ai/api/v1");
        assert_eq!(config.agent.max_turns, 60);
        assert_eq!(config.agent.bash_timeout_secs, 120);
        assert_eq!(config.agent.max_cost_usd, None);

        assert_eq!(config.sandbox.backend, SandboxBackend::Host);
        assert_eq!(config.sandbox.image, None);
        assert_eq!(config.sandbox.runtime, None);
        assert!(config.sandbox.extra_args.is_empty());
        assert!(config.sandbox.command.is_empty());

        assert_eq!(config.config_dir, dir.path());
        assert_eq!(config.resolved_instructions_file(), None);
    }

    #[test]
    fn full_config_parses_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent.md"), "extra instructions").unwrap();
        let text = r#"
poll_interval_secs = 42
state_dir = "state"

[github]
token_env = "MY_TOKEN"
api_url = "https://ghe.example/api/v3"
git_base_url = "https://ghe.example"
owners = ["tweedge", "acme"]
repositories = ["tweedge/goodbar", "other/repo"]
exclude_repositories = ["tweedge/skipme"]
include_forks = true
trusted_authors = ["dependabot[bot]", "tweedge"]

[auto_merge]
enabled = true
authors = ["dependabot[bot]"]
require_all_checks = false
max_changed_files = 12
merge_method = "rebase"

[agent]
enabled = true
mode = "host"
trigger = "all"
command = ["agent", "--go", "{prompt}"]
env = ["ANTHROPIC_API_KEY", "EXTRA"]
instructions_file = "agent.md"
max_attempts = 5
timeout_secs = 60
verify_command = ["cargo", "test"]
model = "test/model"
api_key_env = "MY_OPENROUTER_KEY"
api_url = "https://openrouter.example/api/v1"
max_turns = 12
bash_timeout_secs = 45
max_cost_usd = 2.5

[sandbox]
backend = "container"
image = "ubuntu:24.04"
runtime = "docker"
extra_args = ["--network", "none"]
"#;
        let path = write_config(dir.path(), text);
        let cfg = Config::load(&path).unwrap();

        assert_eq!(cfg.poll_interval_secs, 42);
        assert_eq!(cfg.state_dir, Some(PathBuf::from("state")));
        assert_eq!(cfg.github.token_env, "MY_TOKEN");
        assert_eq!(cfg.github.api_url, "https://ghe.example/api/v3");
        assert_eq!(cfg.github.git_base_url, "https://ghe.example");
        assert_eq!(cfg.github.owners, strings(&["tweedge", "acme"]));
        assert_eq!(
            cfg.github.repositories,
            strings(&["tweedge/goodbar", "other/repo"])
        );
        assert_eq!(
            cfg.github.exclude_repositories,
            strings(&["tweedge/skipme"])
        );
        assert!(cfg.github.include_forks);
        assert_eq!(
            cfg.github.trusted_authors,
            strings(&["dependabot[bot]", "tweedge"])
        );

        assert!(cfg.auto_merge.enabled);
        assert_eq!(cfg.auto_merge.authors, strings(&["dependabot[bot]"]));
        assert!(!cfg.auto_merge.require_all_checks);
        assert_eq!(cfg.auto_merge.max_changed_files, 12);
        assert_eq!(cfg.auto_merge.merge_method, MergeMethod::Rebase);

        assert!(cfg.agent.enabled);
        assert_eq!(cfg.agent.mode, AgentMode::Host);
        assert_eq!(cfg.agent.trigger, AgentTrigger::All);
        assert_eq!(cfg.agent.command, strings(&["agent", "--go", "{prompt}"]));
        assert_eq!(cfg.agent.env, strings(&["ANTHROPIC_API_KEY", "EXTRA"]));
        assert_eq!(cfg.agent.instructions, None);
        assert_eq!(cfg.agent.instructions_file, Some(PathBuf::from("agent.md")));
        assert_eq!(cfg.agent.max_attempts, 5);
        assert_eq!(cfg.agent.timeout_secs, 60);
        assert_eq!(cfg.agent.verify_command, strings(&["cargo", "test"]));
        assert_eq!(cfg.agent.model.as_deref(), Some("test/model"));
        assert_eq!(cfg.agent.api_key_env, "MY_OPENROUTER_KEY");
        assert_eq!(cfg.agent.api_url, "https://openrouter.example/api/v1");
        assert_eq!(cfg.agent.max_turns, 12);
        assert_eq!(cfg.agent.bash_timeout_secs, 45);
        assert_eq!(cfg.agent.max_cost_usd, Some(2.5));

        assert_eq!(cfg.sandbox.backend, SandboxBackend::Container);
        assert_eq!(cfg.sandbox.image.as_deref(), Some("ubuntu:24.04"));
        assert_eq!(cfg.sandbox.runtime.as_deref(), Some("docker"));
        assert_eq!(cfg.sandbox.extra_args, strings(&["--network", "none"]));
        assert!(cfg.sandbox.command.is_empty());

        assert_eq!(cfg.config_dir, dir.path());
        assert_eq!(cfg.resolved_state_dir(), dir.path().join("state"));
        assert_eq!(
            cfg.resolved_instructions_file(),
            Some(dir.path().join("agent.md"))
        );
        assert_eq!(cfg.merge_authors(), strings(&["dependabot[bot]"]));
    }

    #[test]
    fn inline_instructions_parse_without_file() {
        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\ninstructions = \"keep it small\"\n"
        ));
        assert_eq!(cfg.agent.instructions.as_deref(), Some("keep it small"));
        assert_eq!(cfg.agent.instructions_file, None);
        assert_eq!(cfg.resolved_instructions_file(), None);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let cases = [
            ("bogus = 1\n[github]\nowners = [\"tweedge\"]\n", "bogus"),
            ("[github]\nowners = [\"tweedge\"]\nunknown = 1\n", "unknown"),
            (
                "[github]\nowners = [\"tweedge\"]\n[auto_merge]\nunknown = 1\n",
                "unknown",
            ),
            (
                "[github]\nowners = [\"tweedge\"]\n[agent]\nunknown = 1\n",
                "unknown",
            ),
            (
                "[github]\nowners = [\"tweedge\"]\n[sandbox]\nunknown = 1\n",
                "unknown",
            ),
            (
                "config_dir = \"/tmp\"\n[github]\nowners = [\"tweedge\"]\n",
                "config_dir",
            ),
        ];
        for (text, field) in cases {
            let err = load_err(text);
            assert!(err.contains("unknown field"), "field {field}: {err}");
            assert!(err.contains(field), "field {field}: {err}");
        }
    }

    #[test]
    fn requires_owners_or_repositories() {
        let err = load_err("poll_interval_secs = 60\n");
        assert!(err.contains("github.owners"), "{err}");
        assert!(err.contains("github.repositories"), "{err}");

        let err = load_err("[github]\nowners = []\nrepositories = []\n");
        assert!(err.contains("github.owners"), "{err}");

        let (_, cfg) = load_ok("[github]\nrepositories = [\"tweedge/goodbar\"]\n");
        assert_eq!(cfg.github.repositories, strings(&["tweedge/goodbar"]));
        assert!(cfg.github.owners.is_empty());
    }

    #[test]
    fn repository_entries_must_be_owner_name() {
        for bad in [
            "goodbar",
            "a/b/c",
            "/name",
            "owner/",
            "",
            "owner /name",
            "owner/na me",
        ] {
            let text = format!("[github]\nrepositories = [\"{bad}\"]\n");
            let err = load_err(&text);
            assert!(err.contains("github.repositories"), "entry {bad:?}: {err}");
            assert!(err.contains("owner/name"), "entry {bad:?}: {err}");
        }
        for bad in ["goodbar", "a/b/c", "/name", "owner/", ""] {
            let text = format!("{MINIMAL}exclude_repositories = [\"{bad}\"]\n");
            let err = load_err(&text);
            assert!(
                err.contains("github.exclude_repositories"),
                "entry {bad:?}: {err}"
            );
            assert!(err.contains("owner/name"), "entry {bad:?}: {err}");
        }

        let (_, cfg) = load_ok("[github]\nrepositories = [\"tweedge/goodbar\", \"acme/tools\"]\n");
        assert_eq!(
            cfg.github.repositories,
            strings(&["tweedge/goodbar", "acme/tools"])
        );
    }

    #[test]
    fn merge_method_accepts_only_lowercase_variants() {
        for (text, expected) in [
            ("merge", MergeMethod::Merge),
            ("squash", MergeMethod::Squash),
            ("rebase", MergeMethod::Rebase),
        ] {
            assert_eq!(expected.as_str(), text);
            let config_text = format!("{MINIMAL}[auto_merge]\nmerge_method = \"{text}\"\n");
            let (_, cfg) = load_ok(&config_text);
            assert_eq!(cfg.auto_merge.merge_method, expected);
        }
        for bad in ["Merge", "SQUASH", "fast-forward", ""] {
            let config_text = format!("{MINIMAL}[auto_merge]\nmerge_method = \"{bad}\"\n");
            let err = load_err(&config_text);
            assert!(err.contains("unknown variant"), "value {bad:?}: {err}");
        }
    }

    #[test]
    fn agent_mode_accepts_only_lowercase_variants() {
        for (text, expected) in [("external", AgentMode::External), ("host", AgentMode::Host)] {
            let config_text = format!("{MINIMAL}[agent]\nmode = \"{text}\"\n");
            assert_eq!(load_ok(&config_text).1.agent.mode, expected);
        }
        for bad in ["External", "HOST", "local"] {
            let config_text = format!("{MINIMAL}[agent]\nmode = \"{bad}\"\n");
            let err = load_err(&config_text);
            assert!(err.contains("unknown variant"), "value {bad:?}: {err}");
        }
    }

    #[test]
    fn host_mode_requires_model_and_other_defaults() {
        let err = load_err(&format!(
            "{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\n"
        ));
        assert!(err.contains("agent.model"), "{err}");

        let err = load_err(&format!(
            "{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"  \"\n"
        ));
        assert!(err.contains("agent.model"), "{err}");

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"test/model\"\n"
        ));
        assert!(cfg.agent.enabled);
        assert_eq!(cfg.agent.mode, AgentMode::Host);
        assert_eq!(cfg.agent.model.as_deref(), Some("test/model"));
        assert_eq!(cfg.agent.api_key_env, "OPENROUTER_API_KEY");
        assert_eq!(cfg.agent.api_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.agent.max_turns, 60);
        assert_eq!(cfg.agent.bash_timeout_secs, 120);
        assert_eq!(cfg.agent.max_cost_usd, None);

        // Host mode does not require agent.command (even an empty list is fine).
        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"test/model\"\ncommand = []\n"
        ));
        assert!(cfg.agent.command.is_empty());

        // Host mode does not require agent.env, and listing it is harmless.
        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"test/model\"\nenv = [\"EXTRA\"]\n"
        ));
        assert_eq!(cfg.agent.env, strings(&["EXTRA"]));
    }

    #[test]
    fn host_mode_with_agent_disabled_does_not_require_model() {
        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\nenabled = false\nmode = \"host\"\n"
        ));
        assert_eq!(cfg.agent.mode, AgentMode::Host);
        assert_eq!(cfg.agent.model, None);
    }

    #[test]
    fn host_mode_blank_api_settings_and_zero_bounds_are_rejected() {
        let base =
            format!("{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"test/model\"\n");

        for (line, expected) in [
            ("api_key_env = \"  \"\n", "agent.api_key_env"),
            ("api_url = \"\"\n", "agent.api_url"),
            ("max_turns = 0\n", "agent.max_turns"),
            ("bash_timeout_secs = 0\n", "agent.bash_timeout_secs"),
        ] {
            let err = load_err(&format!("{base}{line}"));
            assert!(err.contains(expected), "line {line:?}: {err}");
        }

        // api_key_env/api_url are validated even when the agent is disabled.
        let err = load_err(&format!("{MINIMAL}[agent]\napi_key_env = \"\"\n"));
        assert!(err.contains("agent.api_key_env"), "{err}");
        let err = load_err(&format!("{MINIMAL}[agent]\napi_url = \" \"\n"));
        assert!(err.contains("agent.api_url"), "{err}");
    }

    #[test]
    fn max_cost_usd_must_be_finite_and_positive() {
        let base =
            format!("{MINIMAL}[agent]\nenabled = true\nmode = \"host\"\nmodel = \"test/model\"\n");
        for bad in ["0", "0.0", "-1", "-0.01"] {
            let err = load_err(&format!("{base}max_cost_usd = {bad}\n"));
            assert!(err.contains("agent.max_cost_usd"), "value {bad}: {err}");
            assert!(err.contains("greater than 0"), "value {bad}: {err}");
        }
        for bad in [
            "max_cost_usd = nan",
            "max_cost_usd = inf",
            "max_cost_usd = -inf",
        ] {
            let err = load_err(&format!("{base}{bad}\n"));
            assert!(err.contains("agent.max_cost_usd"), "value {bad}: {err}");
        }
        for (good, expected) in [("0.01", 0.01), ("5", 5.0), ("1.25", 1.25)] {
            let (_, cfg) = load_ok(&format!("{base}max_cost_usd = {good}\n"));
            assert_eq!(cfg.agent.max_cost_usd, Some(expected));
        }
        // Validation applies even when the agent is disabled.
        let err = load_err(&format!("{MINIMAL}[agent]\nmax_cost_usd = 0\n"));
        assert!(err.contains("agent.max_cost_usd"), "{err}");
    }

    #[test]
    fn trigger_accepts_only_lowercase_variants() {
        for (text, expected) in [
            ("ci_failed", AgentTrigger::CiFailed),
            ("all", AgentTrigger::All),
        ] {
            let config_text = format!("{MINIMAL}[agent]\ntrigger = \"{text}\"\n");
            assert_eq!(load_ok(&config_text).1.agent.trigger, expected);
        }
        for bad in ["CiFailed", "ALL", "never"] {
            let config_text = format!("{MINIMAL}[agent]\ntrigger = \"{bad}\"\n");
            let err = load_err(&config_text);
            assert!(err.contains("unknown variant"), "value {bad:?}: {err}");
        }
    }

    #[test]
    fn backend_accepts_only_lowercase_variants() {
        let (_, cfg) = load_ok(&format!("{MINIMAL}[sandbox]\nbackend = \"host\"\n"));
        assert_eq!(cfg.sandbox.backend, SandboxBackend::Host);

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"container\"\nimage = \"ubuntu:24.04\"\n"
        ));
        assert_eq!(cfg.sandbox.backend, SandboxBackend::Container);

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"custom\"\ncommand = [\"wrapper\"]\n"
        ));
        assert_eq!(cfg.sandbox.backend, SandboxBackend::Custom);

        for bad in ["Host", "Container", "podman"] {
            let config_text = format!("{MINIMAL}[sandbox]\nbackend = \"{bad}\"\n");
            let err = load_err(&config_text);
            assert!(err.contains("unknown variant"), "value {bad:?}: {err}");
        }
    }

    #[test]
    fn enabled_agent_requires_command() {
        let err = load_err(&format!("{MINIMAL}[agent]\nenabled = true\ncommand = []\n"));
        assert!(err.contains("agent.command"), "{err}");

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[agent]\nenabled = false\ncommand = []\n"
        ));
        assert!(cfg.agent.command.is_empty());

        let (_, cfg) = load_ok(&format!("{MINIMAL}[agent]\nenabled = true\n"));
        assert_eq!(
            cfg.agent.command,
            strings(&["opencode", "run", "--auto", "{prompt}"])
        );
    }

    #[test]
    fn instructions_and_instructions_file_are_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent.md"), "file instructions").unwrap();
        let path = write_config(
            dir.path(),
            &format!(
                "{MINIMAL}[agent]\ninstructions = \"inline\"\ninstructions_file = \"agent.md\"\n"
            ),
        );
        let err = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(err.contains("agent.instructions"), "{err}");
        assert!(err.contains("agent.instructions_file"), "{err}");
        assert!(err.contains("cannot both be set"), "{err}");
    }

    #[test]
    fn instructions_file_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            &format!("{MINIMAL}[agent]\ninstructions_file = \"missing.md\"\n"),
        );
        let err = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(err.contains("agent.instructions_file"), "{err}");
        assert!(err.contains("does not exist"), "{err}");
        let resolved = dir.path().join("missing.md");
        assert!(err.contains(&resolved.display().to_string()), "{err}");
    }

    #[test]
    fn instructions_file_resolves_relative_to_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/agent.md"), "nested").unwrap();
        let path = write_config(
            dir.path(),
            &format!("{MINIMAL}[agent]\ninstructions_file = \"nested/agent.md\"\n"),
        );
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.agent.instructions, None);
        assert_eq!(
            cfg.resolved_instructions_file(),
            Some(dir.path().join("nested/agent.md"))
        );
    }

    #[test]
    fn absolute_instructions_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let instructions = dir.path().join("absolute.md");
        fs::write(&instructions, "absolute").unwrap();
        let path = write_config(
            dir.path(),
            &format!(
                "{MINIMAL}[agent]\ninstructions_file = \"{}\"\n",
                instructions.display()
            ),
        );
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.resolved_instructions_file(), Some(instructions));
    }

    #[test]
    fn numeric_bounds_are_validated() {
        let err = load_err(&format!("poll_interval_secs = 0\n{MINIMAL}"));
        assert!(err.contains("poll_interval_secs"), "{err}");

        let err = load_err(&format!("{MINIMAL}[agent]\nmax_attempts = 0\n"));
        assert!(err.contains("agent.max_attempts"), "{err}");

        let err = load_err(&format!("{MINIMAL}[agent]\ntimeout_secs = 0\n"));
        assert!(err.contains("agent.timeout_secs"), "{err}");

        let (_, cfg) = load_ok(&format!(
            "poll_interval_secs = 1\n{MINIMAL}[agent]\nmax_attempts = 1\ntimeout_secs = 1\n"
        ));
        assert_eq!(cfg.poll_interval_secs, 1);
        assert_eq!(cfg.agent.max_attempts, 1);
        assert_eq!(cfg.agent.timeout_secs, 1);
    }

    #[test]
    fn backend_specific_fields_are_required() {
        let err = load_err(&format!("{MINIMAL}[sandbox]\nbackend = \"container\"\n"));
        assert!(err.contains("sandbox.image"), "{err}");

        let err = load_err(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"container\"\nimage = \"  \"\n"
        ));
        assert!(err.contains("sandbox.image"), "{err}");

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"container\"\nimage = \"ubuntu:24.04\"\n"
        ));
        assert_eq!(cfg.sandbox.image.as_deref(), Some("ubuntu:24.04"));

        let err = load_err(&format!("{MINIMAL}[sandbox]\nbackend = \"custom\"\n"));
        assert!(err.contains("sandbox.command"), "{err}");

        let err = load_err(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"custom\"\ncommand = []\n"
        ));
        assert!(err.contains("sandbox.command"), "{err}");

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}[sandbox]\nbackend = \"custom\"\ncommand = [\"my-wrapper\"]\n"
        ));
        assert_eq!(cfg.sandbox.command, strings(&["my-wrapper"]));

        let (_, cfg) = load_ok(&format!("{MINIMAL}[sandbox]\nbackend = \"host\"\n"));
        assert_eq!(cfg.sandbox.backend, SandboxBackend::Host);
        assert_eq!(cfg.sandbox.image, None);
    }

    #[test]
    fn state_dir_resolves_relative_and_absolute() {
        let (dir, cfg) = load_ok(&format!("state_dir = \"state\"\n{MINIMAL}"));
        assert_eq!(cfg.resolved_state_dir(), dir.path().join("state"));

        let (_, cfg) = load_ok(&format!(
            "state_dir = \"/var/lib/minion-maintainer\"\n{MINIMAL}"
        ));
        assert_eq!(
            cfg.resolved_state_dir(),
            PathBuf::from("/var/lib/minion-maintainer")
        );
    }

    #[test]
    fn resolved_state_dir_uses_environment_when_unset() {
        let (_, cfg) = load_ok(MINIMAL);
        let expected = default_state_dir_from(
            env_path("XDG_STATE_HOME").as_deref(),
            env_path("HOME").as_deref(),
        );
        assert_eq!(cfg.resolved_state_dir(), expected);
    }

    #[test]
    fn resolve_path_handles_absolute_relative_and_tilde() {
        let config_dir = Path::new("/etc/minion-maintainer");
        let home = Some(Path::new("/home/tweedge"));

        assert_eq!(
            resolve_path(Path::new("state"), config_dir, home),
            PathBuf::from("/etc/minion-maintainer/state")
        );
        assert_eq!(
            resolve_path(Path::new("/var/lib/state"), config_dir, home),
            PathBuf::from("/var/lib/state")
        );
        assert_eq!(
            resolve_path(Path::new("~/state"), config_dir, home),
            PathBuf::from("/home/tweedge/state")
        );
        assert_eq!(
            resolve_path(Path::new("~/"), config_dir, home),
            PathBuf::from("/home/tweedge")
        );
        assert_eq!(
            resolve_path(Path::new("~/a/b"), config_dir, home),
            PathBuf::from("/home/tweedge/a/b")
        );
        // Without HOME, a tilde path is treated like any other relative path.
        assert_eq!(
            resolve_path(Path::new("~/state"), config_dir, None),
            PathBuf::from("/etc/minion-maintainer/~/state")
        );
        // Only a leading "~/" is expanded.
        assert_eq!(
            resolve_path(Path::new("a/~/b"), config_dir, home),
            PathBuf::from("/etc/minion-maintainer/a/~/b")
        );
    }

    #[test]
    fn default_config_path_prefers_xdg_then_home() {
        assert_eq!(
            default_config_path_from(Some(Path::new("/xdg")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/xdg/minion-maintainer/config.toml"))
        );
        assert_eq!(
            default_config_path_from(None, Some(Path::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.config/minion-maintainer/config.toml"
            ))
        );
        assert_eq!(default_config_path_from(None, None), None);
    }

    #[test]
    fn default_state_dir_prefers_xdg_then_home() {
        assert_eq!(
            default_state_dir_from(Some(Path::new("/xdg-state")), Some(Path::new("/home/u"))),
            PathBuf::from("/xdg-state/minion-maintainer")
        );
        assert_eq!(
            default_state_dir_from(None, Some(Path::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/minion-maintainer")
        );
        assert_eq!(
            default_state_dir_from(None, None),
            PathBuf::from(".local/state/minion-maintainer")
        );
    }

    #[test]
    fn merge_authors_falls_back_to_trusted_authors() {
        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}trusted_authors = [\"dependabot[bot]\", \"tweedge\"]\n"
        ));
        assert_eq!(
            cfg.merge_authors(),
            strings(&["dependabot[bot]", "tweedge"])
        );

        let (_, cfg) = load_ok(&format!(
            "{MINIMAL}trusted_authors = [\"dependabot[bot]\", \"tweedge\"]\n[auto_merge]\nauthors = [\"renovate[bot]\"]\n"
        ));
        assert_eq!(cfg.merge_authors(), strings(&["renovate[bot]"]));
    }

    #[test]
    fn load_keeps_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("conf");
        fs::create_dir_all(&nested).unwrap();
        let path = write_config(&nested, &format!("state_dir = \"state\"\n{MINIMAL}"));
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.config_dir, nested);
        assert_eq!(cfg.resolved_state_dir(), nested.join("state"));
    }

    #[test]
    fn load_missing_file_names_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.toml");
        let err = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(err.contains("failed to read config"), "{err}");
        assert!(err.contains("nope.toml"), "{err}");
    }
}
