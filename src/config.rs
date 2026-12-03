use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub orchestrator: Orchestrator,
    #[serde(default)]
    pub agents: Agents,
    #[serde(default)]
    pub status: StatusServer,
    pub projects: Vec<Project>,
}

/// Deliberately no listen-address option: private access uses a localhost proxy.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusServer {
    pub enabled: bool,
    pub port: u16,
}
impl Default for StatusServer {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8044,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Orchestrator {
    pub poll_interval_seconds: u64,
    pub worker_timeout_seconds: u64,
    pub coordinator_timeout_seconds: u64,
    pub dream_time: String,
    pub runtime_dir: PathBuf,
    pub notify_url: Option<String>,
}
impl Default for Orchestrator {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 30,
            worker_timeout_seconds: 3600,
            coordinator_timeout_seconds: 300,
            dream_time: "03:00".into(),
            runtime_dir: "~/.local/state/maistro".into(),
            notify_url: None,
        }
    }
}

impl Orchestrator {
    pub(crate) fn notification_url(&self) -> Result<Option<reqwest::Url>> {
        self.notify_url
            .as_deref()
            .map(|value| {
                let url = reqwest::Url::parse(value).map_err(|_| {
                    anyhow::anyhow!("orchestrator.notify_url must be an HTTP(S) URL")
                })?;
                ensure!(
                    matches!(url.scheme(), "http" | "https") && url.has_host(),
                    "orchestrator.notify_url must be an HTTP(S) URL"
                );
                Ok(url)
            })
            .transpose()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Agents {
    pub provider: Provider,
    pub coordinator_provider: Option<Provider>,
    /// Model IDs/aliases understood by the selected CLI; omitted values use provider defaults.
    pub coordinator: Option<String>,
    pub worker: Option<String>,
    /// Explicit effort overrides; omission leaves CLI configuration/defaults intact.
    pub coordinator_effort: Option<String>,
    pub worker_effort: Option<String>,
    pub claude: PathBuf,
    /// JSON file containing user-scoped mcpServers (normally ~/.claude.json).
    pub claude_mcp_config: PathBuf,
    pub codex: PathBuf,
    pub codex_home: PathBuf,
    pub agy: PathBuf,
    pub agy_mcp_config: PathBuf,
    pub mcp_server: String,
    pub github_token_file: PathBuf,
}
impl Default for Agents {
    fn default() -> Self {
        Self {
            provider: Provider::Codex,
            coordinator_provider: None,
            coordinator: None,
            worker: None,
            coordinator_effort: None,
            worker_effort: None,
            claude: "claude".into(),
            claude_mcp_config: "~/.claude.json".into(),
            codex: "codex".into(),
            codex_home: std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("~/.codex")),
            agy: "agy".into(),
            agy_mcp_config: "~/.gemini/config/mcp_config.json".into(),
            mcp_server: "appflowy".into(),
            github_token_file: "~/.config/maistro/github-token".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Codex,
    Claude,
    Agy,
}
impl Agents {
    pub fn coordinator_provider(&self) -> Provider {
        self.coordinator_provider.unwrap_or(self.provider)
    }

    fn validate_settings(&self) -> Result<()> {
        for (role, provider, model, effort) in [
            (
                "coordinator",
                self.coordinator_provider(),
                self.coordinator(),
                &self.coordinator_effort,
            ),
            ("worker", self.provider, self.worker(), &self.worker_effort),
        ] {
            if let Some(model) = model {
                provider.validate_model(&format!("agents.{role}"), model)?;
            }
            provider.validate_effort(&format!("agents.{role}_effort"), effort.as_deref())?;
        }
        Ok(())
    }

    pub fn coordinator(&self) -> Option<&str> {
        self.coordinator
            .as_deref()
            .or(match self.coordinator_provider() {
                Provider::Codex => Some("gpt-6-luna"),
                Provider::Claude => Some("haiku"),
                Provider::Agy => None,
            })
    }
    pub fn worker(&self) -> Option<&str> {
        self.worker.as_deref().or(self.provider.default_worker())
    }

    pub fn executable(&self, provider: Provider) -> &Path {
        match provider {
            Provider::Codex => &self.codex,
            Provider::Claude => &self.claude,
            Provider::Agy => &self.agy,
        }
    }
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }

    fn default_worker(self) -> Option<&'static str> {
        match self {
            Self::Codex => Some("gpt-6-astra"),
            Self::Claude => Some("opus"),
            Self::Agy => None,
        }
    }

    fn validate_effort(self, field: &str, effort: Option<&str>) -> Result<()> {
        let supported: &[&str] = match self {
            Self::Codex => &[
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
            ],
            Self::Claude | Self::Agy => &["low", "medium", "high", "xhigh", "max"],
        };
        if let Some(effort) = effort {
            ensure!(
                supported.contains(&effort),
                "{field}: unsupported effort {effort:?} for {}; supported values: {} (omit to inherit configuration/defaults)",
                self.name(),
                supported.join(", ")
            );
        }
        Ok(())
    }

    fn validate_model(self, field: &str, model: &str) -> Result<()> {
        ensure!(
            !model.trim().is_empty()
                && !model.starts_with('-')
                && !model.chars().any(char::is_control),
            "{field}: {} requires a nonempty model ID or alias, not a CLI option",
            self.name()
        );
        // Custom CLI aliases remain supported; reject recognizable IDs from the other provider.
        let incompatible = match self {
            Self::Codex => {
                model.starts_with("claude-")
                    || [
                        "haiku",
                        "sonnet",
                        "opus",
                        "sonnet[1m]",
                        "opus[1m]",
                        "opusplan",
                    ]
                    .contains(&model)
            }
            Self::Claude => model.starts_with("gpt-") || ["o1", "o3", "o4-mini"].contains(&model),
            // Antigravity's available model slugs depend on the account and backend.
            Self::Agy => false,
        };
        ensure!(
            !incompatible,
            "{field}: model {model:?} belongs to another provider; choose a {} model ID or alias, or omit to use defaults",
            self.name()
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Pr,
    Master,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    pub worker: Option<String>,
    pub worker_effort: Option<String>,
    /// Independent overrides of the coordinator's model and effort.
    #[serde(skip_serializing)]
    pub manager_model: Option<String>,
    #[serde(skip_serializing)]
    pub manager_effort: Option<String>,
    pub repo: PathBuf,
    pub appflowy_url: Option<String>,
    pub appflowy_page: Option<String>,
    /// Link identifying one Shortcut workflow in the configured MCP workspace.
    pub shortcut_url: Option<String>,
    /// Exact workflow name in the configured MCP workspace; must resolve uniquely.
    pub shortcut_workflow: Option<String>,
    /// Positive workflow ID in the configured MCP workspace.
    pub shortcut_workflow_id: Option<u64>,
    /// Optional read-only API polling; both fields must be supplied together.
    pub shortcut_workspace: Option<String>,
    #[serde(skip_serializing)]
    pub shortcut_token_file: Option<PathBuf>,
    /// Exact vault-relative path to a Vaultite .base with a same-named story folder.
    pub vaultite_base: Option<String>,
    /// Selected provider MCP server name; defaults to the story source's connection.
    pub mcp_server: Option<String>,
    pub mode: Mode,
    pub base_branch: String,
    #[serde(default = "origin", with = "optional_name")]
    pub remote: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub statuses: Statuses,
}
impl Project {
    pub fn worker_provider(&self, agents: &Agents) -> Provider {
        self.provider.unwrap_or(agents.provider)
    }
    pub fn worker<'a>(&'a self, agents: &'a Agents) -> Option<&'a str> {
        let provider = self.worker_provider(agents);
        self.worker.as_deref().or(if provider == agents.provider {
            agents.worker()
        } else {
            provider.default_worker()
        })
    }
    pub fn worker_effort<'a>(&'a self, agents: &'a Agents) -> Option<&'a str> {
        self.worker_effort.as_deref().or(agents
            .worker_effort
            .as_deref()
            .filter(|_| self.worker_provider(agents) == agents.provider))
    }
    pub fn manager_model<'a>(&'a self, agents: &'a Agents) -> Option<&'a str> {
        self.manager_model
            .as_deref()
            .or_else(|| agents.coordinator())
    }
    pub fn manager_effort<'a>(&'a self, agents: &'a Agents) -> Option<&'a str> {
        self.manager_effort
            .as_deref()
            .or(agents.coordinator_effort.as_deref())
    }
    pub(crate) fn manager_prompt(&self) -> Result<Option<String>> {
        let prompt = self.repository_prompt("maistro-manager.md")?;
        Ok((!prompt.trim().is_empty()).then_some(prompt))
    }
    pub(crate) fn repository_prompt(&self, filename: &str) -> Result<String> {
        let path = self.repo.join(filename);
        match std::fs::read_to_string(&path) {
            Ok(contents) => Ok(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(error)
                .with_context(|| format!("{}: read prompt file {}", self.id, path.display())),
        }
    }
    pub fn validate_agent_settings(&self, agents: &Agents) -> Result<()> {
        let worker_provider = self.worker_provider(agents);
        let coordinator_provider = agents.coordinator_provider();
        if let Some(model) = &self.worker {
            worker_provider.validate_model(&format!("projects.{}.worker", self.id), model)?;
        }
        worker_provider.validate_effort(
            &format!("projects.{}.worker_effort", self.id),
            self.worker_effort.as_deref(),
        )?;
        if let Some(model) = &self.manager_model {
            coordinator_provider
                .validate_model(&format!("projects.{}.manager_model", self.id), model)?;
        }
        coordinator_provider.validate_effort(
            &format!("projects.{}.manager_effort", self.id),
            self.manager_effort.as_deref(),
        )
    }

    pub fn shortcut_api(&self) -> bool {
        self.shortcut_token_file.is_some()
    }
    pub fn is_shortcut(&self) -> bool {
        self.shortcut_url.is_some()
            || self.shortcut_workflow.is_some()
            || self.shortcut_workflow_id.is_some()
    }
    pub fn is_vaultite(&self) -> bool {
        self.vaultite_base.is_some()
    }
    pub fn is_appflowy(&self) -> bool {
        !self.is_shortcut() && !self.is_vaultite()
    }
    pub fn source_name(&self) -> &'static str {
        if self.is_shortcut() {
            "Shortcut"
        } else if self.is_vaultite() {
            "Vaultite"
        } else {
            "AppFlowy"
        }
    }
    pub fn mcp_server<'a>(&'a self, agents: &'a Agents) -> &'a str {
        self.mcp_server.as_deref().unwrap_or_else(|| {
            if self.is_shortcut() {
                "shortcut"
            } else if self.is_vaultite() {
                "vaultite"
            } else {
                &agents.mcp_server
            }
        })
    }
    pub fn board_url(&self) -> Option<&str> {
        self.shortcut_url
            .as_deref()
            .or(self.appflowy_url.as_deref())
    }
}

fn origin() -> Option<String> {
    Some("origin".into())
}
fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Statuses {
    pub backlog: String,
    pub ready: String,
    pub in_progress: String,
    #[serde(with = "optional_name")]
    pub review: Option<String>,
    pub done: String,
    pub blocked: String,
    #[serde(with = "optional_name")]
    pub cancelled: Option<String>,
}
// Only an explicit false disables a named setting.
mod optional_name {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value {
            Name(String),
            Disabled(bool),
        }
        match Value::deserialize(d)? {
            Value::Name(name) => Ok(Some(name)),
            Value::Disabled(false) => Ok(None),
            Value::Disabled(true) => Err(serde::de::Error::custom("expected a string or false")),
        }
    }

    pub fn serialize<S: Serializer>(value: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(label) => label.serialize(s),
            None => false.serialize(s),
        }
    }
}
impl Default for Statuses {
    fn default() -> Self {
        Self {
            backlog: "Backlog".into(),
            ready: "Ready".into(),
            in_progress: "In Progress".into(),
            review: Some("Review".into()),
            done: "Done".into(),
            blocked: "Blocked".into(),
            cancelled: Some("Cancelled".into()),
        }
    }
}
impl Config {
    pub fn requires_github_token(&self) -> bool {
        self.projects
            .iter()
            .any(|p| p.enabled && p.remote.is_some())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let path = path.canonicalize().context("open configuration file")?;
        let mut config: Self = toml::from_str(&std::fs::read_to_string(&path)?)
            .context("invalid configuration; legacy pipeline settings must be migrated (see config.example.toml)")?;
        let root = path.parent().unwrap();
        config.orchestrator.runtime_dir = resolve(&config.orchestrator.runtime_dir, root)?;
        config.agents.claude_mcp_config = resolve(&config.agents.claude_mcp_config, root)?;
        config.agents.agy_mcp_config = resolve(&config.agents.agy_mcp_config, root)?;
        config.agents.codex_home = resolve(&config.agents.codex_home, root)?;
        config.agents.github_token_file = resolve(&config.agents.github_token_file, root)?;
        if config.agents.codex.components().count() > 1 {
            config.agents.codex = resolve(&config.agents.codex, root)?;
        }
        if config.agents.claude.components().count() > 1 {
            config.agents.claude = resolve(&config.agents.claude, root)?;
        }
        if config.agents.agy.components().count() > 1 {
            config.agents.agy = resolve(&config.agents.agy, root)?;
        }
        for p in &mut config.projects {
            if let Some(path) = &p.shortcut_token_file {
                ensure!(
                    !path.as_os_str().is_empty(),
                    "{}: shortcut_token_file must not be empty",
                    p.id
                );
                p.shortcut_token_file = Some(resolve(path, root)?);
            }
            p.repo = resolve(&p.repo, root)?
                .canonicalize()
                .with_context(|| format!("{}: repository does not exist", p.id))?;
        }
        config.validate()?;
        Ok(config)
    }
    pub(crate) fn validate_agent_settings(&self) -> Result<()> {
        self.agents.validate_settings()?;
        for project in &self.projects {
            project.validate_agent_settings(&self.agents)?;
        }
        for provider in [Provider::Codex, Provider::Claude, Provider::Agy] {
            if self.uses_provider(provider) {
                ensure!(
                    !self.agents.executable(provider).as_os_str().is_empty(),
                    "agents.{} executable must not be empty",
                    provider.name()
                );
            }
        }
        Ok(())
    }

    pub(crate) fn uses_provider(&self, provider: Provider) -> bool {
        self.agents.coordinator_provider() == provider
            || self
                .projects
                .iter()
                .any(|p| p.enabled && p.worker_provider(&self.agents) == provider)
    }

    pub(crate) fn uses_effort(&self, provider: Provider) -> bool {
        let agents = &self.agents;
        (agents.coordinator_provider() == provider
            && (agents.coordinator_effort.is_some()
                || self
                    .projects
                    .iter()
                    .any(|p| p.enabled && p.manager_effort.is_some())))
            || self.projects.iter().any(|p| {
                p.enabled
                    && p.worker_provider(agents) == provider
                    && p.worker_effort(agents).is_some()
            })
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_agent_settings()?;
        crate::dream::parse_time(&self.orchestrator.dream_time)?;
        self.orchestrator.notification_url()?;
        ensure!(
            self.status.port > 0,
            "status.port must be between 1 and 65535"
        );
        ensure!(!self.projects.is_empty(), "configure at least one project");
        ensure!(
            self.orchestrator.poll_interval_seconds > 0
                && self.orchestrator.worker_timeout_seconds > 0
                && self.orchestrator.coordinator_timeout_seconds > 0,
            "timeouts and polling interval must be positive"
        );
        ensure!(
            identifier(&self.agents.mcp_server),
            "invalid MCP server name"
        );
        let mut ids = HashSet::new();
        let mut repos = HashSet::new();
        let mut servers = std::collections::HashMap::new();
        let mut vaultite_bases = HashSet::new();
        for p in &self.projects {
            ensure!(
                identifier(&p.id) && ids.insert(&p.id),
                "invalid or duplicate project ID: {}",
                p.id
            );
            ensure!(
                p.repo.is_absolute() && p.repo.is_dir(),
                "{}: repository must be an existing absolute directory",
                p.id
            );
            ensure!(
                repos.insert(&p.repo),
                "projects must have different repositories"
            );
            ensure!(
                [
                    p.appflowy_url.is_some(),
                    p.appflowy_page.is_some(),
                    p.shortcut_url.is_some(),
                    p.shortcut_workflow.is_some(),
                    p.shortcut_workflow_id.is_some(),
                    p.vaultite_base.is_some(),
                ]
                .into_iter()
                .filter(|present| *present)
                .count()
                    == 1,
                "{}: specify exactly one appflowy_url, appflowy_page, shortcut_url, shortcut_workflow, shortcut_workflow_id or vaultite_base",
                p.id
            );
            ensure!(
                p.appflowy_url
                    .as_ref()
                    .or(p.appflowy_page.as_ref())
                    .or(p.shortcut_url.as_ref())
                    .or(p.shortcut_workflow.as_ref())
                    .is_none_or(|s| !s.trim().is_empty()),
                "empty board target"
            );
            ensure!(
                p.shortcut_workflow_id.is_none_or(|id| id > 0),
                "{}: shortcut_workflow_id must be a positive integer",
                p.id
            );
            ensure!(
                !p.base_branch.trim().is_empty()
                    && !p.base_branch.starts_with('-')
                    && p.remote
                        .as_deref()
                        .is_none_or(|remote| !remote.trim().is_empty() && !remote.starts_with('-')),
                "invalid base branch or remote"
            );
            ensure!(
                p.mode == Mode::Master || p.remote.is_some(),
                "{}: remote = false requires mode = \"master\"",
                p.id
            );
            ensure!(
                p.shortcut_workspace.is_some() == p.shortcut_token_file.is_some(),
                "{}: shortcut_workspace and shortcut_token_file must be configured together",
                p.id
            );
            if let Some(workspace) = &p.shortcut_workspace {
                ensure!(
                    p.is_shortcut(),
                    "{}: Shortcut API settings require a Shortcut workflow",
                    p.id
                );
                ensure!(
                    !workspace.is_empty()
                        && workspace
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "{}: invalid shortcut_workspace slug",
                    p.id
                );
                ensure!(
                    p.shortcut_token_file
                        .as_ref()
                        .is_some_and(|p| !p.as_os_str().is_empty()),
                    "{}: shortcut_token_file must not be empty",
                    p.id
                );
                if let Some(url) = &p.shortcut_url {
                    let url = reqwest::Url::parse(url).context("invalid shortcut_url")?;
                    ensure!(
                        url.path_segments().and_then(|mut s| s.next()) == Some(workspace),
                        "{}: shortcut_url workspace does not match shortcut_workspace",
                        p.id
                    );
                }
            }
            let server = p.mcp_server(&self.agents);
            ensure!(identifier(server), "{}: invalid MCP server name", p.id);
            if let Some(previous) = servers.insert(server, p.source_name()) {
                ensure!(
                    previous == p.source_name(),
                    "MCP server {server} cannot serve both {previous} and {}",
                    p.source_name()
                );
            }
            if let Some(path) = &p.vaultite_base {
                ensure!(
                    path.ends_with(".base")
                        && path.trim() == path
                        && !path.contains(['\\', ':'])
                        && !path.chars().any(char::is_control)
                        && path
                            .split('/')
                            .all(|part| !part.is_empty() && !part.starts_with('.')),
                    "{}: vaultite_base must be a vault-relative .base path",
                    p.id
                );
                let folder = Path::new(path.strip_suffix(".base").unwrap());
                ensure!(
                    vaultite_bases.iter().all(
                        |(other_server, other_folder): &(&str, &Path)| server != *other_server
                            || !folder.starts_with(other_folder)
                                && !other_folder.starts_with(folder)
                    ),
                    "{}: Vaultite Base story folders must not overlap on the same MCP server",
                    p.id
                );
                vaultite_bases.insert((server, folder));
            }
            if let Some(url) = &p.shortcut_url {
                let url = reqwest::Url::parse(url).context("invalid shortcut_url")?;
                ensure!(
                    url.scheme() == "https"
                        && url.host_str() == Some("app.shortcut.com")
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.port().is_none()
                        && url
                            .path_segments()
                            .is_some_and(|s| s.filter(|s| !s.is_empty()).count() >= 2),
                    "{}: shortcut_url must be an https://app.shortcut.com/<workspace>/... workflow link",
                    p.id
                );
            }
            let s = &p.statuses;
            let statuses: Vec<&String> =
                [&s.backlog, &s.ready, &s.in_progress, &s.done, &s.blocked]
                    .into_iter()
                    .chain(s.review.iter())
                    .chain(s.cancelled.iter())
                    .collect();
            ensure!(
                p.mode != Mode::Pr || s.review.is_some(),
                "{}: review cannot be disabled in PR mode",
                p.id
            );
            ensure!(
                statuses.iter().all(|s| !s.trim().is_empty())
                    && statuses.iter().copied().collect::<HashSet<_>>().len() == statuses.len(),
                "{}: status labels must be distinct and nonempty",
                p.id
            );
            ensure!(
                !self.orchestrator.runtime_dir.starts_with(&p.repo),
                "runtime_dir must be outside managed repositories"
            );
        }
        Ok(())
    }
}
pub fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
fn resolve(path: &Path, root: &Path) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(PathBuf::from(
            std::env::var_os("HOME").context("HOME is required for ~/ paths")?,
        )
        .join(rest));
    }
    Ok(if path.is_absolute() {
        path.into()
    } else {
        root.join(path)
    })
}
