use crate::{
    config::{Config, Mode, Project, Provider},
    dream::{self, Dream, DreamReport},
    github,
    model::{self, Assignment, Completion, Coordination, Outcome, Report, Snapshot},
    process,
    status::{BoardRead, ReadState, Reason},
    vaultite,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(crate) enum Invocation<'a> {
    Coordinator(&'a [&'a Project]),
    Story(&'a Project),
    Dream(&'a Project),
    Manager(&'a Project),
}

impl<'a> Invocation<'a> {
    pub fn project(self) -> Option<&'a Project> {
        match self {
            Self::Coordinator(_) => None,
            Self::Story(project) | Self::Dream(project) | Self::Manager(project) => Some(project),
        }
    }

    fn provider(self, config: &Config) -> Provider {
        match self {
            Self::Coordinator(_) | Self::Manager(_) => config.agents.coordinator_provider(),
            Self::Story(p) | Self::Dream(p) => p.worker_provider(&config.agents),
        }
    }

    pub fn settings(
        self,
        config: &'a Config,
        temporary: &'a Path,
    ) -> (String, Option<&'a str>, Option<&'a str>, &'a Path, Duration) {
        let agents = &config.agents;
        let worker_timeout = Duration::from_secs(config.orchestrator.worker_timeout_seconds);
        match self {
            Self::Coordinator(_) => (
                "coordinator".into(),
                agents.coordinator(),
                agents.coordinator_effort.as_deref(),
                temporary,
                Duration::from_secs(config.orchestrator.coordinator_timeout_seconds),
            ),
            Self::Story(project) | Self::Dream(project) => (
                project.id.clone(),
                project.worker(agents),
                project.worker_effort(agents),
                &project.repo,
                worker_timeout,
            ),
            Self::Manager(project) => (
                format!("manager-{}", project.id),
                project.manager_model(agents),
                project.manager_effort(agents),
                &project.repo,
                worker_timeout,
            ),
        }
    }
}

#[derive(Clone)]
pub struct AgentRunner {
    pub config: Config,
}

impl AgentRunner {
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    /// Reuse the selected server transport/auth; expose only coordination tools.
    pub fn mcp_config(&self, project: &Project) -> Result<toml::Value> {
        match self.config.agents.coordinator_provider() {
            Provider::Codex => self.codex_mcp_config(project),
            Provider::Claude => crate::claude::poll_config(&self.config, project),
            Provider::Agy => crate::agy::poll_config(&self.config, project),
        }
    }

    fn codex_mcp_config(&self, project: &Project) -> Result<toml::Value> {
        let config = self.codex_user_config()?;
        let mut server = config
            .get("mcp_servers")
            .and_then(|v| v.get(project.mcp_server(&self.config.agents)))
            .with_context(|| {
                format!(
                    "{}: configured MCP server {} missing",
                    project.id,
                    project.mcp_server(&self.config.agents)
                )
            })?
            .clone();
        let table = server.as_table_mut().context("invalid MCP configuration")?;
        if project.is_vaultite() {
            vaultite::validate_connection(&server)?;
            return Ok(server);
        }
        let (reads, writes) = source_tools(project);
        table.insert(
            "enabled_tools".into(),
            toml::Value::Array(reads.iter().chain(writes).map(|s| (*s).into()).collect()),
        );
        table.remove("disabled_tools");
        table.insert("enabled".into(), true.into());
        table.insert("required".into(), true.into());
        let policies = table
            .entry("tools")
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("invalid MCP tool policies")?;
        // Compact database commands share one tool-level approval gate, including
        // read commands. The coordinator prompt restricts its mutation commands.
        let approvals = writes
            .iter()
            .copied()
            .chain((!project.is_shortcut()).then_some("appflowy_database"));
        for tool in approvals {
            let policy = policies
                .entry(tool)
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .context("invalid MCP tool policy")?;
            policy.insert("approval_mode".into(), "approve".into());
        }
        Ok(server)
    }

    fn codex_user_config(&self) -> Result<toml::Value> {
        let path = self.config.agents.codex_home.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(config) => toml::from_str(&config).context("invalid Codex configuration"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(toml::Value::Table(Default::default()))
            }
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    pub async fn validate_cli(&self) -> Result<()> {
        self.config.validate_agent_settings()?;
        if self.config.requires_github_token() {
            github::read_token(&self.config.agents.github_token_file)?;
        }
        if self.config.uses_provider(Provider::Codex) {
            self.validate_codex().await?;
        }
        if self.config.uses_provider(Provider::Claude) {
            crate::claude::validate(&self.config).await?;
        }
        if self.config.uses_provider(Provider::Agy) {
            crate::agy::validate(&self.config).await?;
        }
        let coordinator = self.config.agents.coordinator_provider();
        for project in self.config.projects.iter().filter(|p| p.enabled) {
            if project.is_shortcut() {
                self.validate_agent_mcp(coordinator, project)?;
            } else {
                self.mcp_config(project)?;
            }
            let worker = project.worker_provider(&self.config.agents);
            if !project.is_vaultite() && worker != coordinator && dream::has_dreams(&project.repo) {
                self.validate_agent_mcp(worker, project)?;
            }
        }
        Ok(())
    }

    fn validate_agent_mcp(&self, provider: Provider, project: &Project) -> Result<()> {
        match provider {
            Provider::Codex => self.codex_mcp_config(project).map(drop),
            Provider::Claude => crate::claude::validate_source(&self.config, project),
            Provider::Agy => crate::agy::validate_source(&self.config, project),
        }
    }

    async fn validate_codex(&self) -> Result<()> {
        let mut cmd = Command::new(&self.config.agents.codex);
        cmd.args(["exec", "--help"]);
        let help = process::checked(cmd, Duration::from_secs(15)).await?;
        for flag in [
            "--json",
            "--output-schema",
            "--ephemeral",
            "--ignore-user-config",
        ] {
            ensure!(help.contains(flag), "installed Codex lacks {flag}");
        }
        let mut cmd = Command::new(&self.config.agents.codex);
        cmd.args(["login", "status"])
            .env("CODEX_HOME", &self.config.agents.codex_home);
        process::checked(cmd, Duration::from_secs(15)).await?;
        Ok(())
    }

    async fn invoke(
        &self,
        invocation: Invocation<'_>,
        prompt: &str,
        schema: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.config.validate_agent_settings()?;
        match invocation.provider(&self.config) {
            Provider::Codex => self.invoke_codex(invocation, prompt, schema, cancel).await,
            Provider::Claude => {
                crate::claude::invoke(&self.config, invocation, prompt, schema, cancel).await
            }
            Provider::Agy => {
                crate::agy::invoke(&self.config, invocation, prompt, schema, cancel).await
            }
        }
    }

    async fn invoke_codex(
        &self,
        invocation: Invocation<'_>,
        prompt: &str,
        schema: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let project = invocation.project();
        let runtime = &self.config.orchestrator.runtime_dir;
        let log_dir = runtime.join("logs");
        std::fs::create_dir_all(&log_dir)?;
        // Schema/results are transient handoff files, never a recovery store.
        let temporary = tempfile::Builder::new()
            .prefix("invocation-")
            .tempdir_in(runtime)?;
        let output = temporary.path().join("result.json");
        let (role, model, effort, cwd, timeout) =
            invocation.settings(&self.config, temporary.path());
        let log = log_dir.join(format!("{role}-{}.jsonl", uuid::Uuid::new_v4()));
        let mut cmd = Command::new(&self.config.agents.codex);
        cmd.current_dir(cwd)
            .env("CODEX_HOME", &self.config.agents.codex_home)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "--no-daemon",
                "-a",
                "never",
                "exec",
                "--ephemeral",
                "--json",
                "--color",
                "never",
                "--skip-git-repo-check",
                "-m",
                model.context("missing Codex model")?,
                "-C",
            ])
            .arg(cwd);
        if let Some(schema) = &schema {
            let schema_path = temporary.path().join("schema.json");
            std::fs::write(&schema_path, serde_json::to_vec(schema)?)?;
            cmd.arg("--output-schema")
                .arg(schema_path)
                .arg("-o")
                .arg(&output);
        }
        for setting in ["features.multi_agent=false", "features.hooks=false"] {
            cmd.args(["-c", setting]);
        }
        if let Some(effort) = effort {
            cmd.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
        }
        github::configure_agent(&mut cmd, project, &self.config.agents.github_token_file)?;
        if project.is_some() {
            // Inherit normal configuration, tools, PATH and credentials. No outer sandbox.
            cmd.args([
                "--sandbox",
                "danger-full-access",
                "-c",
                "shell_environment_policy.inherit=\"all\"",
                "-c",
                "shell_environment_policy.ignore_default_excludes=true",
                "-c",
                "shell_environment_policy.exclude=[]",
                "-c",
                "shell_environment_policy.include_only=[]",
            ]);
            // Story workers have no source connection. Dreams may use their own project's source.
            let mut servers = std::collections::BTreeSet::from([
                self.config.agents.mcp_server.as_str(),
                "shortcut",
                "vaultite",
            ]);
            servers.extend(
                self.config
                    .projects
                    .iter()
                    .map(|p| p.mcp_server(&self.config.agents)),
            );
            if let Invocation::Dream(project) = invocation
                && !project.is_vaultite()
            {
                self.codex_mcp_config(project)?;
                let name = project.mcp_server(&self.config.agents);
                servers.remove(name);
                // Inherit transport and authentication from the user config.
                let (reads, writes) = dream_source_tools(project);
                let tools = json!(reads.iter().chain(writes).collect::<Vec<_>>());
                for setting in [
                    "enabled=true",
                    "required=false",
                    "disabled_tools=[]",
                    &format!("enabled_tools={tools}"),
                ] {
                    cmd.args(["-c", &format!("mcp_servers.{name}.{setting}")]);
                }
                for tool in writes
                    .iter()
                    .copied()
                    .chain((!project.is_shortcut()).then_some("appflowy_database"))
                {
                    cmd.args([
                        "-c",
                        &format!("mcp_servers.{name}.tools.{tool}.approval_mode=\"approve\""),
                    ]);
                }
            }
            // An absent server must not become an incomplete entry containing only
            // enabled=false: Codex still deserializes its transport configuration.
            let user_config = self.codex_user_config()?;
            servers.retain(|name| {
                user_config
                    .get("mcp_servers")
                    .and_then(|servers| servers.get(*name))
                    .is_some()
            });
            for server in servers {
                cmd.args(["-c", &format!("mcp_servers.{server}.enabled=false")]);
            }
        } else if let Invocation::Coordinator(coordinator_projects) = invocation {
            cmd.args(["--ignore-user-config", "--sandbox", "read-only"]);
            for setting in [
                "features.shell_tool=false",
                "features.unified_exec=false",
                "features.apps=false",
                "features.plugins=false",
                "web_search=\"disabled\"",
            ] {
                cmd.args(["-c", setting]);
            }
            let mut servers = std::collections::BTreeSet::new();
            // A shared MCP connection needs the union of tools for this pass.
            // Legacy Shortcut access is a superset of API-backed detail access.
            let mut connection_projects = coordinator_projects.to_vec();
            connection_projects.sort_by_key(|p| p.shortcut_api());
            for project in connection_projects.into_iter().filter(|p| !p.is_vaultite()) {
                let server = project.mcp_server(&self.config.agents);
                if servers.insert(server) {
                    cmd.args([
                        "-c",
                        &format!(
                            "mcp_servers.{server}={}",
                            inline_toml(&self.codex_mcp_config(project)?)?
                        ),
                    ]);
                }
            }
        }
        cmd.arg("-");
        tracing::info!(role, model, configured_effort=effort.unwrap_or("inherited/default"), provider="codex", log=%log.display(), "agent starting");
        let result = process::run(cmd, prompt, timeout, cancel, Some(&log))
            .await
            .with_context(|| format!("{role}: agent failed; inspect {}", log.display()))?;
        ensure!(
            result.code == 0,
            "{role}: Codex exited {}; inspect {}",
            result.code,
            log.display()
        );
        let mut completed = false;
        for line in result.stdout.lines() {
            let event: Value = serde_json::from_str(line).context("invalid Codex JSON event")?;
            ensure!(
                event["type"] != "turn.failed" && event["type"] != "error",
                "{role}: Codex turn failed; inspect {}",
                log.display()
            );
            completed |= event["type"] == "turn.completed";
        }
        ensure!(completed, "{role}: Codex did not complete its turn");
        if schema.is_none() {
            return Ok(Value::Null);
        }
        let bytes = std::fs::read(&output).context("agent did not produce a structured result")?;
        serde_json::from_slice(&bytes).context("invalid agent result")
    }

    pub async fn coordinate(
        &self,
        snapshot: &Snapshot,
        selected: &[String],
        cancel: &CancellationToken,
    ) -> Result<Coordination> {
        let projects: Vec<_> = self
            .config
            .projects
            .iter()
            .filter(|p| p.enabled && selected.contains(&p.id))
            .collect();
        let mut project_context = Vec::new();
        let mut healthy = Vec::new();
        let mut native = Coordination::default();
        let mut vaultite_bases = Vec::new();
        let timeout = Duration::from_secs(self.config.orchestrator.coordinator_timeout_seconds);
        for p in projects {
            let mut value = serde_json::to_value(p).expect("serializable project");
            value["mcp_server"] = json!(p.mcp_server(&self.config.agents));
            value["source"] = json!(p.source_name());
            if p.is_vaultite() {
                let config = self.mcp_config(p)?;
                let active = snapshot
                    .active
                    .iter()
                    .find(|story| story.project_id == p.id);
                let pending = snapshot
                    .pending
                    .iter()
                    .find(|completion| completion.story.project_id == p.id);
                let board = match vaultite::snapshot(&config, p, timeout, cancel).await {
                    Ok(board) => board,
                    Err(error) => {
                        source_read_failed(&mut native, p, &error);
                        continue;
                    }
                };
                if let Some(story) = active {
                    if !board.in_progress(p, &story.story_id) {
                        native.cancel.push(story.clone());
                    }
                    native
                        .observations
                        .push(board.observation(p, Reason::Occupied, None));
                    continue;
                }
                if let Some(completion) = pending {
                    let target = completion_target(p, completion)?;
                    let reason =
                        match vaultite::deliver(&config, p, completion, target, timeout, cancel)
                            .await
                        {
                            Ok(recorded) => {
                                native.acknowledged.push(completion.id.clone());
                                if recorded {
                                    native.recorded.push(completion.id.clone());
                                }
                                Reason::Occupied
                            }
                            Err(error) => {
                                source_retry(&mut native, p, "result delivery", &error);
                                Reason::UpdateFailed
                            }
                        };
                    native.observations.push(board.observation(p, reason, None));
                    continue;
                }
                if !board.has_work(p) {
                    native
                        .observations
                        .push(board.observation(p, Reason::NoEligibleWork, None));
                    continue;
                }
                match board.coordinator_view(p) {
                    Ok(snapshot) => value["vaultite_base_snapshot"] = snapshot,
                    Err(error) => {
                        source_read_failed(&mut native, p, &error);
                        continue;
                    }
                }
                vaultite_bases.push((p, config, board));
            }
            if p.shortcut_api() {
                match crate::shortcut::board(
                    p,
                    Duration::from_secs(self.config.orchestrator.coordinator_timeout_seconds),
                    cancel,
                )
                .await
                {
                    Ok(board) => value["shortcut_api_board"] = board,
                    Err(error) => {
                        source_read_failed(&mut native, p, &error);
                        continue;
                    }
                }
            }
            if p.is_appflowy() {
                let config = self.mcp_config(p)?;
                match crate::poll::board_context(
                    &config,
                    p,
                    Duration::from_secs(self.config.orchestrator.coordinator_timeout_seconds),
                    cancel,
                )
                .await
                {
                    Ok(board) => value["appflowy_board"] = board,
                    Err(error) => {
                        source_read_failed(&mut native, p, &error);
                        continue;
                    }
                }
            }
            project_context.push(value);
            healthy.push(p);
        }
        let projects = healthy;
        if projects.is_empty() {
            return Ok(native);
        }
        // Failed API projects cannot be written, cancelled, assigned, or acknowledged
        // by a coordinator handling other healthy projects.
        let snapshot = Snapshot {
            active: snapshot
                .active
                .iter()
                .filter(|s| projects.iter().any(|p| p.id == s.project_id))
                .cloned()
                .collect(),
            pending: snapshot
                .pending
                .iter()
                .filter(|c| projects.iter().any(|p| p.id == c.story.project_id))
                .cloned()
                .collect(),
        };
        // Resolve delivery before invoking the coordinator: a PR reference or a
        // changed project default must not reroute a completed master assignment.
        let pending: Vec<Value> = snapshot
            .pending
            .iter()
            .map(|completion| {
                let project = projects
                    .iter()
                    .find(|p| p.id == completion.story.project_id)
                    .context("pending completion has no selected project")?;
                let mut value = serde_json::to_value(completion)?;
                value["target_status"] = json!(completion_target(project, completion)?);
                Ok(value)
            })
            .collect::<Result<_>>()?;
        let mut prompt = format!(
            "{}\n\nPROJECTS={}\nSNAPSHOT={}\n",
            include_str!("../prompts/coordinator.md"),
            serde_json::to_string(&project_context)?,
            json!({"active": snapshot.active, "pending": pending})
        );
        for project in &projects {
            let custom = project.repository_prompt("maistro-coordinator.md")?;
            if !custom.is_empty() {
                prompt.push_str(&format!(
                    "\nPROJECT COORDINATOR INSTRUCTIONS (apply only to project {}):\n{}\n",
                    serde_json::to_string(&project.id)?,
                    custom
                ));
            }
        }
        let mut result: Coordination = serde_json::from_value(
            self.invoke(
                Invocation::Coordinator(&projects),
                &prompt,
                Some(model::coordination_schema()),
                cancel,
            )
            .await?,
        )?;
        result.validate(
            &projects.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
            &snapshot,
        )?;
        ensure!(
            result.vaultite_blockers.iter().all(|blocker| {
                vaultite_bases
                    .iter()
                    .any(|(p, _, _)| p.id == blocker.project_id)
            }),
            "Vaultite blocker refers to a different source"
        );
        for (project, config, board) in vaultite_bases {
            finish_vaultite_decision(&mut result, project, &config, board, timeout, cancel).await;
        }
        result.retry_projects.extend(native.retry_projects);
        result.notes.extend(native.notes);
        result.observations.extend(native.observations);
        result.acknowledged.extend(native.acknowledged);
        result.recorded.extend(native.recorded);
        result.cancel.extend(native.cancel);
        Ok(result)
    }

    pub async fn work(
        &self,
        project: &Project,
        assignment: &Assignment,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        project.validate_agent_settings(&self.config.agents)?;
        let prompt = worker_prompt(project, assignment)?;
        let report: Report = serde_json::from_value(
            self.invoke(
                Invocation::Story(project),
                &prompt,
                Some(model::report_schema()),
                cancel,
            )
            .await?,
        )?;
        report.validate(assignment.effective_mode(project.mode))?;
        if project.remote.is_none() && report.outcome == Outcome::Completed {
            let commit = report
                .commit
                .as_deref()
                .context("missing local story commit")?;
            verify_local_commit(project, commit, cancel).await?;
        }
        Ok(report)
    }

    pub(crate) async fn manage(
        &self,
        project: &Project,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.invoke(Invocation::Manager(project), prompt, None, cancel)
            .await?;
        Ok(())
    }

    pub(crate) async fn dream(
        &self,
        project: &Project,
        dream: &Dream,
        cancel: &CancellationToken,
    ) -> Result<DreamReport> {
        let branch = match project.mode {
            Mode::Master => &project.base_branch,
            Mode::Pr => {
                ensure!(
                    project.base_branch != dream::BRANCH,
                    "the dreams branch must be distinct from the base branch in PR mode"
                );
                dream::BRANCH
            }
        };
        let custom = project.repository_prompt("maistro-worker.md")?;
        let git = json!({
            "mode": project.mode, "base_branch": project.base_branch, "remote": git_remote(project),
            "branch": branch
        });
        let mut source = serde_json::to_value(project)?;
        source["mcp_server"] = json!(project.mcp_server(&self.config.agents));
        source["source"] = json!(project.source_name());
        let input = json!({"name": dream.name, "instructions": dream.instructions});
        let prompt = format!(
            "{}\n\nREPOSITORY={}\nGIT={git}\nPROJECT={source}\nDREAM={input}\n\nPROJECT INSTRUCTIONS:\n{custom}",
            include_str!("../prompts/dream.md"),
            project.repo.display()
        );
        let report: DreamReport = serde_json::from_value(
            self.invoke(
                Invocation::Dream(project),
                &prompt,
                Some(model::dream_report_schema()),
                cancel,
            )
            .await?,
        )?;
        ensure!(
            !report.summary.trim().is_empty(),
            "dream worker returned no summary"
        );
        if let Some(commit) = &report.commit {
            validate_commit_sha(commit)?;
            ensure!(
                !report.tests.is_empty(),
                "dream commit has no testing evidence"
            );
            if let Some(remote) = &project.remote {
                let reference = format!("refs/heads/{branch}");
                let mut cmd = Command::new("git");
                cmd.current_dir(&project.repo)
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .args([
                        "ls-remote",
                        "--exit-code",
                        "--refs",
                        "--",
                        remote,
                        &reference,
                    ]);
                github::configure_worker(
                    &mut cmd,
                    &github::read_token(&self.config.agents.github_token_file)?,
                )?;
                let result = process::run(cmd, "", Duration::from_secs(30), cancel, None).await?;
                ensure!(
                    result.code == 0 && result.stdout.trim() == format!("{commit}\t{reference}"),
                    "could not confirm dream commit at the configured remote branch {branch}"
                );
            } else {
                verify_local_commit(project, commit, cancel).await?;
            }
        }
        Ok(report)
    }
}

fn git_remote(project: &Project) -> Value {
    match &project.remote {
        Some(remote) => json!(remote),
        None => json!(false),
    }
}

fn validate_commit_sha(commit: &str) -> Result<()> {
    ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "worker must report a full commit SHA"
    );
    Ok(())
}

async fn verify_local_commit(
    project: &Project,
    commit: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    validate_commit_sha(commit)?;
    let reference = format!("refs/heads/{}", project.base_branch);
    let mut cmd = Command::new("git");
    cmd.current_dir(&project.repo)
        .args(["merge-base", commit, &reference]);
    let result = process::run(cmd, "", Duration::from_secs(30), cancel, None).await?;
    ensure!(
        result.code == 0 && result.stdout.trim() == commit,
        "could not confirm commit {commit} on the configured local base branch {}",
        project.base_branch
    );
    Ok(())
}

fn completion_target<'a>(project: &'a Project, completion: &Completion) -> Result<&'a str> {
    match (completion.report.outcome, completion.mode) {
        (Outcome::Blocked, _) => Ok(&project.statuses.blocked),
        (Outcome::Completed, Mode::Master) => Ok(&project.statuses.done),
        (Outcome::Completed, Mode::Pr) => project
            .statuses
            .review
            .as_deref()
            .context("PR completion requires an enabled review status"),
    }
}

fn source_retry(
    result: &mut Coordination,
    project: &Project,
    operation: &str,
    error: &anyhow::Error,
) {
    tracing::warn!(project=%project.id, source=project.source_name(), operation, error=%format!("{error:#}"), "story source operation failed");
    result.retry_projects.push(project.id.clone());
    result.notes.push(format!(
        "{}: {} {operation} failed; retrying",
        project.id,
        project.source_name()
    ));
}

fn source_read_failed(result: &mut Coordination, project: &Project, error: &anyhow::Error) {
    source_retry(result, project, "board read", error);
    result.observations.push(BoardRead {
        project_id: project.id.clone(),
        counts: None,
        read: ReadState::Failed,
        reason: Reason::ReadFailed,
        counted_assignment: None,
    });
}

async fn finish_vaultite_decision(
    result: &mut Coordination,
    project: &Project,
    config: &toml::Value,
    board: vaultite::Base,
    timeout: Duration,
    cancel: &CancellationToken,
) {
    let reported_reason = result
        .observations
        .iter()
        .find(|read| read.project_id == project.id)
        .map_or(Reason::NoEligibleWork, |read| read.reason);
    result
        .observations
        .retain(|read| read.project_id != project.id);
    let mut assignment = result
        .assignments
        .iter()
        .position(|a| a.project_id == project.id)
        .map(|index| result.assignments.remove(index));
    let blocker = result
        .vaultite_blockers
        .iter()
        .find(|blocker| blocker.project_id == project.id);
    let mut reason = if result.retry_projects.contains(&project.id) {
        reported_reason
    } else {
        Reason::Dependencies
    };
    if let Some(blocker) = blocker {
        match vaultite::decide(
            config,
            project,
            &board,
            &blocker.story_id,
            Some(&blocker.reason),
            timeout,
            cancel,
        )
        .await
        {
            Ok(()) => reason = Reason::RequirementsBlocked,
            Err(error) => {
                source_retry(result, project, "blocker update", &error);
                reason = Reason::UpdateFailed;
            }
        }
    } else if let Some(mut selected) = assignment.take() {
        let outcome = async {
            board.prepare_assignment(project, &mut selected)?;
            let invalid_delivery = story_branch(project, &selected)
                .err()
                .map(|err| err.to_string());
            vaultite::decide(
                config,
                project,
                &board,
                &selected.story_id,
                invalid_delivery.as_deref(),
                timeout,
                cancel,
            )
            .await?;
            Ok::<_, anyhow::Error>(invalid_delivery.is_none())
        }
        .await;
        match outcome {
            Ok(true) => {
                reason = Reason::WorkSelected;
                assignment = Some(selected);
            }
            Ok(false) => reason = Reason::RequirementsBlocked,
            Err(error) => {
                source_retry(result, project, "story claim", &error);
                reason = Reason::ClaimFailed;
            }
        }
    }
    result
        .observations
        .push(board.observation(project, reason, assignment.as_ref()));
    result.assignments.extend(assignment);
}

fn story_branch(project: &Project, assignment: &Assignment) -> Result<Option<String>> {
    let mode = assignment.effective_mode(project.mode);
    ensure!(
        mode != Mode::Pr || project.remote.is_some(),
        "PR delivery requires a named remote. Request direct delivery or set the project's remote to a configured Git remote"
    );
    ensure!(
        mode != Mode::Pr || project.statuses.review.is_some(),
        "PR delivery is unavailable because review is disabled; enable review or request direct delivery"
    );
    if mode == Mode::Pr {
        let branch = assignment
            .pr
            .as_ref()
            .and_then(|pr| pr.branch.clone())
            .unwrap_or_else(|| format!("maistro/{}/{}", project.id, assignment.story_id));
        ensure!(
            branch != project.base_branch && branch != "HEAD" && !branch.starts_with('-'),
            "PR story branch must be a branch name distinct from the base branch"
        );
        // Validate the literal ref, without --branch's @{-n} checkout expansion.
        let valid = std::process::Command::new("git")
            .args(["check-ref-format", &format!("refs/heads/{branch}")])
            .output()
            .context("validate PR story branch")?;
        ensure!(valid.status.success(), "invalid PR story branch name");
        Ok(Some(branch))
    } else {
        Ok(None)
    }
}

pub fn worker_prompt(project: &Project, assignment: &Assignment) -> Result<String> {
    let mode = assignment.effective_mode(project.mode);
    let branch = story_branch(project, assignment)?;
    let custom = project.repository_prompt("maistro-worker.md")?;
    let git = json!({
        "mode":mode, "base_branch":project.base_branch, "remote":git_remote(project),
        "story_branch": branch,
        "story_marker":format!("{} story: {}", project.source_name(), assignment.story_id)
    });
    let mut prompt = format!(
        "{}\n\nREPOSITORY={}\nGIT={}\nASSIGNMENT={}\n",
        include_str!("../prompts/worker.md")
            .replace(
                "{{GIT_REMOTE_INSTRUCTIONS}}",
                if project.remote.is_some() {
                    include_str!("../prompts/worker-remote.md")
                } else {
                    ""
                }
            )
            .replace(
                "{{GIT_MODE_INSTRUCTIONS}}",
                match mode {
                    Mode::Pr => include_str!("../prompts/worker-pr.md"),
                    Mode::Master if project.remote.is_none() =>
                        include_str!("../prompts/worker-local.md"),
                    Mode::Master => include_str!("../prompts/worker-master.md"),
                }
            ),
        project.repo.display(),
        git,
        serde_json::to_string(assignment)?
    );
    if !custom.is_empty() {
        prompt.push_str(&format!("\nPROJECT INSTRUCTIONS:\n{custom}\n"));
    }
    Ok(prompt)
}

fn inline_toml(value: &toml::Value) -> Result<String> {
    Ok(match value {
        toml::Value::Table(table) => format!(
            "{{{}}}",
            table
                .iter()
                .map(|(k, v)| Ok(format!("{}={}", serde_json::to_string(k)?, inline_toml(v)?)))
                .collect::<Result<Vec<_>>>()?
                .join(",")
        ),
        toml::Value::Array(array) => format!(
            "[{}]",
            array
                .iter()
                .map(inline_toml)
                .collect::<Result<Vec<_>>>()?
                .join(",")
        ),
        toml::Value::String(s) => serde_json::to_string(s)?,
        other => other.to_string(),
    })
}

pub(crate) fn source_tools(
    project: &Project,
) -> (&'static [&'static str], &'static [&'static str]) {
    let reads: &[&str] = if project.shortcut_api() {
        &[
            "get_story",
            "list_story_comments",
            "get_doc",
            "search_docs",
            "get_epic",
            "get_iteration",
            "read_file",
        ]
    } else if project.is_shortcut() {
        &[
            "list_workflows",
            "get_workflow",
            "list_workflow_states",
            "list_workflow_stories",
            "list_stories",
            "search_stories",
            "get_story",
            "list_story_comments",
            "get_doc",
            "search_docs",
            "get_epic",
            "get_iteration",
            "read_file",
        ]
    } else {
        &["appflowy_fetch", "appflowy_database", "appflowy_rows"]
    };
    let writes: &[&str] = if project.is_shortcut() {
        &["update_story", "create_story_comment"]
    } else {
        &["appflowy_rows", "appflowy_update"]
    };
    (reads, writes)
}

pub(crate) fn dream_source_tools(
    project: &Project,
) -> (&'static [&'static str], &'static [&'static str]) {
    if project.is_shortcut() {
        (
            &[
                "list_workflows",
                "get_workflow",
                "list_workflow_states",
                "list_workflow_stories",
                "list_stories",
                "search_stories",
                "get_story",
                "get_doc",
            ],
            &["create_story"],
        )
    } else {
        (&["appflowy_fetch", "appflowy_database"], &["appflowy_rows"])
    }
}
