use crate::{
    agent::AgentRunner,
    config::{Config, Mode},
    dream::{Dream, Dreams},
    github,
    model::{Assignment, Completion, Coordination, Outcome, Report, Snapshot, StoryRef},
    poll, process,
    schedule::Schedule,
    status::{
        self, Counts, DreamRejection, DreamRequest, ManagerRejection, ManagerRequest, Reason,
        Status,
    },
};
use anyhow::{Context, Result, ensure};
use chrono::Local;
use fs2::FileExt;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{process::Command, task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;

/// OS locks prevent overlapping daemons. Their contents carry no workflow state.
struct Lock(File);
impl Lock {
    fn acquire(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        file.try_lock_exclusive()
            .with_context(|| format!("another maistro process holds {}", path.display()))?;
        Ok(Self(file))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

struct Active {
    story: StoryRef,
    mode: Mode,
    cancel: CancellationToken,
    started: Instant,
}
#[derive(Default)]
struct State {
    active: BTreeMap<String, Active>,
    pending: BTreeMap<String, Completion>,
}
impl State {
    fn busy(&self, id: &str) -> bool {
        self.active.contains_key(id) || self.pending.contains_key(id)
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            active: self.active.values().map(|a| a.story.clone()).collect(),
            pending: self.pending.values().cloned().collect(),
        }
    }
    fn cancel(&mut self, story: &StoryRef) {
        if let Some(a) = self
            .active
            .get(&story.project_id)
            .filter(|a| &a.story == story)
        {
            tracing::info!(project=%story.project_id, story=%story.story_id, "board revoked work; stopping worker");
            a.cancel.cancel();
        }
        // The worker may have finished while Luna was checking cancellation.
        if self
            .pending
            .get(&story.project_id)
            .is_some_and(|c| &c.story == story)
        {
            self.pending.remove(&story.project_id);
        }
    }
    fn finish(&mut self, assignment: Assignment, result: Result<Report>) -> Result<()> {
        let active = self
            .active
            .remove(&assignment.project_id)
            .context("worker has no active assignment")?;
        if let Err(e) = &result {
            // Never reuse a repository if we cannot confirm its previous process stopped.
            if e.downcast_ref::<process::UnconfirmedTermination>()
                .is_some()
            {
                return Err(result.unwrap_err());
            }
        }
        if active.cancel.is_cancelled() {
            return Ok(());
        }
        let report = result.unwrap_or_else(|e| {
            Report::blocked(format!(
                "Worker failed: {e:#}. Inspect existing work before retrying."
            ))
        });
        let elapsed_seconds = active.started.elapsed().as_secs();
        tracing::info!(project=%assignment.project_id, story=%assignment.story_id, outcome=?report.outcome, "worker finished; awaiting board update");
        self.pending.insert(
            assignment.project_id,
            Completion {
                id: uuid::Uuid::new_v4().to_string(),
                story: active.story,
                elapsed_seconds,
                mode: active.mode,
                report,
            },
        );
        Ok(())
    }
}

#[derive(Default)]
struct ManagerTrigger {
    previous_counts: Option<Counts>,
    awaiting_drain: bool,
}

impl ManagerTrigger {
    fn observe(&mut self, counts: Option<Counts>, recorded_terminal: bool) {
        self.awaiting_drain |= recorded_terminal;
        if let Some(counts) = counts
            && let Some(previous) = self.previous_counts.replace(counts)
        {
            self.awaiting_drain |= counts.review > previous.review
                || counts.done > previous.done
                || counts.blocked > previous.blocked;
        }
    }
}

pub struct Engine {
    pub config: Config,
    pub agents: AgentRunner,
}
impl Engine {
    pub fn new(config: Config) -> Self {
        Self {
            agents: AgentRunner::new(config.clone()),
            config,
        }
    }
    /// Check the remote tool manifest without reading or mutating boards.
    pub async fn validate_source_tools(&self) -> Result<()> {
        let mut checked = HashSet::new();
        for project in self
            .config
            .projects
            .iter()
            .filter(|p| p.enabled && !p.is_shortcut())
        {
            if checked.insert(project.mcp_server(&self.config.agents)) {
                let config = self.agents.mcp_config(project)?;
                let client = if project.is_vaultite() {
                    crate::mcp::Client::connect_vaultite(&config).await?
                } else {
                    crate::mcp::Client::connect(&config).await?
                };
                client.close().await;
            }
        }
        Ok(())
    }
    pub async fn validate(&self) -> Result<()> {
        self.config.validate()?;
        self.agents.validate_cli().await?;
        let mut seen = HashSet::new();
        for p in self.config.projects.iter().filter(|p| p.enabled) {
            if p.shortcut_api() {
                crate::shortcut::read_token(
                    p.shortcut_token_file.as_deref().unwrap(),
                    p.shortcut_workspace.as_deref().unwrap(),
                )?;
            }
            let root = git_output(&p.repo, &["rev-parse", "--show-toplevel"]).await?;
            ensure!(
                Path::new(&root).canonicalize()? == p.repo.canonicalize()?,
                "{}: repo must be the checkout root",
                p.id
            );
            let common = git_output(
                &p.repo,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?;
            ensure!(
                seen.insert(std::fs::canonicalize(common)?),
                "projects cannot share a Git repository, including linked worktrees"
            );
            if let Some(remote) = &p.remote {
                git_output(&p.repo, &["check-ref-format", "--branch", &p.base_branch]).await?;
                git_output(&p.repo, &["remote", "get-url", remote]).await?;
            } else {
                let reference = format!("refs/heads/{}", p.base_branch);
                git_output(&p.repo, &["show-ref", "--verify", &reference])
                    .await
                    .with_context(|| {
                        format!("{}: local base branch {} must exist", p.id, p.base_branch)
                    })?;
            }
        }
        Ok(())
    }
    pub async fn run(&self, shutdown: CancellationToken) -> Result<()> {
        std::fs::create_dir_all(&self.config.orchestrator.runtime_dir)?;
        let _daemon = Lock::acquire(&self.config.orchestrator.runtime_dir.join("daemon.lock"))?;
        self.validate().await?;
        let mut repo_locks = vec![];
        for p in self.config.projects.iter().filter(|p| p.enabled) {
            let common = git_output(
                &p.repo,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?;
            repo_locks.push(Lock::acquire(&Path::new(&common).join("maistro.lock"))?);
        }
        let stop = shutdown.child_token();
        let mut diagnostics = Status::new(&self.config);
        let (published, receiver) = tokio::sync::watch::channel(Arc::new(diagnostics.snapshot()));
        let (request_sender, mut dream_requests) =
            tokio::sync::mpsc::channel(self.config.projects.len());
        let (manager_sender, mut manager_requests) =
            tokio::sync::mpsc::channel(self.config.projects.len());
        let mut server = JoinSet::new();
        if self.config.status.enabled {
            let listener = status::bind(self.config.status.port).await?;
            tracing::info!(address=%listener.local_addr()?, "status server listening");
            server.spawn(status::serve(
                listener,
                receiver,
                request_sender,
                manager_sender,
                stop.child_token(),
            ));
        }
        let mut status_tick = tokio::time::interval(Duration::from_secs(1));
        status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut workers = JoinSet::new();
        let mut dream_workers = JoinSet::new();
        let mut manager_workers = JoinSet::new();
        let mut manager_triggers: BTreeMap<_, _> = self
            .config
            .projects
            .iter()
            .filter(|p| p.enabled)
            .map(|p| (p.id.clone(), ManagerTrigger::default()))
            .collect();
        let notification = self
            .config
            .orchestrator
            .notification_url()?
            .map(|url| {
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map(|client| (client, url))
            })
            .transpose()?;
        let mut notifications = JoinSet::new();
        let mut awaiting_drain = false;
        let mut dreams = Dreams::new(&self.config)?;
        let mut coordinator = JoinSet::new();
        let mut state = State::default();
        let interval = Duration::from_secs(self.config.orchestrator.poll_interval_seconds);
        let mut schedule = Schedule::new(
            self.config
                .projects
                .iter()
                .filter(|p| p.enabled)
                .map(|p| p.id.clone()),
        );
        let mut polls = JoinSet::new();
        let (poll_sender, mut poll_results) =
            tokio::sync::mpsc::channel(self.config.projects.len());
        for project in self.config.projects.iter().filter(|p| p.enabled) {
            if project.shortcut_api() {
                polls.spawn(crate::shortcut::run(
                    project.clone(),
                    interval,
                    Duration::from_secs(self.config.orchestrator.coordinator_timeout_seconds),
                    poll_sender.clone(),
                    stop.child_token(),
                ));
                continue;
            }
            if project.is_shortcut() {
                schedule.periodically(&project.id, interval);
                continue;
            }
            polls.spawn(poll::run(
                self.agents.mcp_config(project)?,
                project.clone(),
                interval,
                Duration::from_secs(self.config.orchestrator.coordinator_timeout_seconds),
                poll_sender.clone(),
                stop.child_token(),
            ));
        }
        drop(poll_sender);
        let mut pass = BTreeMap::new();
        let mut scheduled_dreams = BTreeMap::new();
        let mut dream_pass = BTreeMap::new();
        let mut requested_dreams = BTreeMap::new();
        let mut manual_pass = BTreeMap::new();
        // Briefly coalesce independent startup observations and simultaneous events.
        let mut coalesce_until = Instant::now() + Duration::from_millis(100);
        tracing::info!(projects = repo_locks.len(), "maistro started");
        let mut result: Result<()> = async {
            loop {
                if stop.is_cancelled() { break; }
                if coordinator.is_empty() && Instant::now() >= coalesce_until {
                    pass = schedule.ready();
                    if !pass.is_empty() {
                        let minute = dreams.scheduled_minute(Local::now().naive_local());
                        dream_pass = pass.keys().filter_map(|id| {
                            scheduled_dreams.remove(id).filter(|day| Some(*day) == minute)
                                .map(|day| (id.clone(), day))
                        }).collect();
                        manual_pass = pass.keys().filter_map(|id| requested_dreams.remove(id).map(|reply| (id.clone(), reply))).collect();
                        diagnostics.coordinator_started();
                        let mut snapshot = state.snapshot();
                        snapshot.active.retain(|s| pass.contains_key(&s.project_id));
                        snapshot.pending.retain(|c| pass.contains_key(&c.story.project_id));
                        let selected: Vec<_> = pass.keys().cloned().collect();
                        let agents = self.agents.clone();
                        let cancel = stop.child_token();
                        coordinator.spawn(async move { agents.coordinate(&snapshot, &selected, &cancel).await });
                    }
                }
                for (id, project) in &schedule.projects { diagnostics.poll_dirty(id, project.dirty()); }
                if awaiting_drain
                    && state.active.is_empty()
                    && state.pending.is_empty()
                    && dream_workers.is_empty()
                    && coordinator.is_empty()
                    && Instant::now() >= coalesce_until
                    && schedule.settled()
                    && let Some(counts) = diagnostics.drained_story_counts()
                    && let Some((client, url)) = &notification
                {
                    awaiting_drain = false;
                    notifications.spawn(notify_finished(client.clone(), url.clone(), counts));
                }
                let deadline = schedule.deadline().map(|d| d.max(coalesce_until));
                published.send_replace(Arc::new(diagnostics.snapshot()));
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    outcome = server.join_next(), if !server.is_empty() => {
                        outcome.context("status server disappeared")???;
                        anyhow::bail!("status server stopped unexpectedly");
                    }
                    _ = status_tick.tick() => {
                        if self.config.status.enabled {
                            diagnostics.refresh_project_actions(&self.config);
                        }
                        let now = Local::now().naive_local();
                        if dreams.scheduled_minute(now).is_none() {
                            scheduled_dreams.clear();
                            dream_pass.clear();
                        }
                        let Some(day) = dreams.take_scheduled_day(now)? else {
                            continue;
                        };
                        for project in self.config.projects.iter().filter(|p| p.enabled) {
                            let id = &project.id;
                            if schedule.is_paused(id) || state.busy(id) {
                                continue;
                            }
                            match dreams.prepare(project, day) {
                                Ok(Some(_)) => {
                                    scheduled_dreams.insert(id.clone(), day);
                                    // The first poll would invalidate a pass that started before it.
                                    schedule.wake_after_initial_poll(id);
                                }
                                Ok(None) => {}
                                Err(error) => tracing::warn!(project=%id, error=%format!("{error:#}"), "dream discovery failed"),
                            }
                        }
                    }
                    _ = notifications.join_next(), if !notifications.is_empty() => {},
                    Some(ManagerRequest { project_id: id, reply }) = manager_requests.recv(), if self.config.status.enabled => {
                        if reply.is_closed() {
                            continue;
                        }
                        let rejection = match self.config.projects.iter().find(|p| p.id == id) {
                            None => ManagerRejection::UnknownProject,
                            Some(p) if !p.enabled => ManagerRejection::Disabled,
                            Some(project) => match project.manager_prompt().transpose() {
                                None => ManagerRejection::NotConfigured,
                                Some(_) if schedule.is_paused(&id) || state.busy(&id)
                                    || (!coordinator.is_empty() && pass.contains_key(&id))
                                    || requested_dreams.contains_key(&id) => ManagerRejection::Busy,
                                Some(prompt) => {
                                    self.start_manager(project, prompt, &mut schedule, &mut diagnostics, &mut manager_workers, &stop);
                                    let _ = reply.send(Ok(()));
                                    continue;
                                }
                            },
                        };
                        let _ = reply.send(Err(rejection));
                    }
                    Some(DreamRequest { project_id: id, reply }) = dream_requests.recv(), if self.config.status.enabled => {
                        if reply.is_closed() {
                            continue;
                        }
                        let rejection = match self.config.projects.iter().find(|p| p.id == id) {
                            None => Some(DreamRejection::UnknownProject),
                            Some(p) if !p.enabled => Some(DreamRejection::Disabled),
                            Some(_) if schedule.is_paused(&id) || state.busy(&id) => Some(DreamRejection::Busy),
                            Some(_) if requested_dreams.contains_key(&id) || manual_pass.contains_key(&id) => Some(DreamRejection::AlreadyRequested),
                            Some(_) => None,
                        };
                        if let Some(reason) = rejection {
                            let _ = reply.send(Err(reason));
                        } else {
                            // A request must use a pass started after it arrived.
                            schedule.wake(&id);
                            requested_dreams.insert(id, reply);
                        }
                    }
                    outcome = coordinator.join_next(), if !coordinator.is_empty() => {
                        match outcome.context("coordinator disappeared")?? {
                            Ok(update) => {
                                diagnostics.coordinator_finished_for(Some(&update.observations), &pass.keys().cloned().collect::<Vec<_>>());
                                // Arm only once the source has recorded a successful result.
                                awaiting_drain |= notification.is_some() && state.pending.values().any(|c| {
                                    c.report.outcome == Outcome::Completed && update.acknowledged.contains(&c.id)
                                });
                                let released: Vec<_> = state.pending.values()
                                    .filter(|c| update.acknowledged.contains(&c.id) || update.cancel.contains(&c.story))
                                    .map(|c| c.story.project_id.clone()).collect();
                                let mut dream_starts = Vec::new();
                                let mut manager_starts = Vec::new();
                                let now = Local::now().naive_local();
                                let minute = dreams.scheduled_minute(now);
                                for (id, generation) in &pass {
                                    let manual = manual_pass.remove(id).filter(|reply| !reply.is_closed());
                                    let counts = update.board_counts(id);
                                    let has_assignment = update.assignments.iter().any(|a| &a.project_id == id);
                                    let current = schedule.is_current(id, *generation);
                                    let recorded_terminal = state.pending.get(id).is_some_and(|c| update.recorded.contains(&c.id))
                                        || (counts.is_some() && update.observations.iter().any(|read| {
                                            &read.project_id == id && read.reason == Reason::RequirementsBlocked
                                        }));
                                    if let Some(trigger) = manager_triggers.get_mut(id) {
                                        trigger.observe(counts, recorded_terminal);
                                    }
                                    if update.retry_projects.contains(id) {
                                        schedule.retry(id, interval);
                                        if let Some(reply) = manual {
                                            let _ = reply.send(Err(DreamRejection::BoardUnavailable));
                                        }
                                        continue;
                                    }
                                    schedule.acknowledge(id, *generation);
                                    if let Some(trigger) = manager_triggers.get_mut(id)
                                        && trigger.awaiting_drain
                                    {
                                        let project = self.config.projects.iter().find(|p| &p.id == id).unwrap();
                                        match project.manager_prompt().transpose() {
                                            None => trigger.awaiting_drain = false,
                                            Some(_) if recorded_terminal || counts.is_none() => {
                                                // Observations may precede the terminal write. Read again before dispatch.
                                                schedule.wake(id);
                                                if counts.is_none() {
                                                    schedule.retry(id, interval);
                                                }
                                            }
                                            Some(prompt) if current && !state.busy(id) && !has_assignment
                                                && counts.is_some_and(Counts::queue_empty) =>
                                            {
                                                manager_starts.push((project, prompt));
                                            }
                                            _ => {}
                                        }
                                    }
                                    let scheduled = minute.is_some() && dream_pass.get(id).copied() == minute;
                                    if manual.is_none() && !scheduled {
                                        continue;
                                    }
                                    let queue = counts.map(Counts::queue_empty);
                                    let reason = if queue == Some(false) || has_assignment {
                                        DreamRejection::StoriesQueued
                                    } else if state.busy(id) {
                                        DreamRejection::Busy
                                    } else if !schedule.is_current(id, *generation) {
                                        DreamRejection::BoardChanged
                                    } else if queue.is_none() {
                                        DreamRejection::BoardUnavailable
                                    } else {
                                        dream_starts.push((id.clone(), manual));
                                        continue;
                                    };
                                    if let Some(reply) = manual {
                                        let _ = reply.send(Err(reason));
                                    }
                                }
                                self.apply(update, &mut state, &mut workers, &stop, &mut diagnostics)?;
                                for (project, prompt) in manager_starts {
                                    manager_triggers.get_mut(&project.id).unwrap().awaiting_drain = false;
                                    self.start_manager(project, prompt, &mut schedule, &mut diagnostics, &mut manager_workers, &stop);
                                }
                                for (id, manual) in dream_starts {
                                    if schedule.is_paused(&id) {
                                        if let Some(reply) = manual {
                                            let _ = reply.send(Err(DreamRejection::Busy));
                                        }
                                        continue;
                                    }
                                    let project = self.config.projects.iter().find(|p| p.id == id).unwrap().clone();
                                    // The instructions may have changed while the coordinator was reading the board.
                                    let phase = match dreams.prepare(&project, now.date()) {
                                        Ok(Some(phase)) => phase,
                                        Ok(None) => {
                                            if let Some(reply) = manual {
                                                let _ = reply.send(Err(DreamRejection::Ineligible));
                                            }
                                            continue;
                                        }
                                        Err(error) => {
                                            tracing::warn!(project=%id, error=%format!("{error:#}"), "dream discovery failed");
                                            if let Some(reply) = manual {
                                                let _ = reply.send(Err(DreamRejection::DiscoveryFailed));
                                            }
                                            continue;
                                        }
                                    };
                                    if manual.is_none() && dreams.scheduled_minute(Local::now().naive_local()) != minute {
                                        continue;
                                    }
                                    let tasks = dreams.start(&id, phase)
                                        .with_context(|| format!("{id}: checkpoint dream phase"))?;
                                    schedule.pause(&id);
                                    diagnostics.dream_started(&id);
                                    let agents = self.agents.clone();
                                    let token_file = self.config.agents.github_token_file.clone();
                                    let cancel = stop.child_token();
                                    dream_workers.spawn(async move {
                                        let result = run_dreams(&agents, &project, tasks, &token_file, &cancel).await;
                                        (id, result)
                                    });
                                    if let Some(reply) = manual {
                                        let _ = reply.send(Ok(()));
                                    }
                                }
                                for id in released { schedule.wake(&id); }
                                for id in state.pending.keys().filter(|id| pass.contains_key(*id)) {
                                    schedule.wake(id);
                                    schedule.retry(id, interval);
                                }
                                coalesce_until = Instant::now() + Duration::from_millis(100);
                            }
                            Err(e) => {
                                diagnostics.coordinator_finished_for(None, &pass.keys().cloned().collect::<Vec<_>>());
                                if e.downcast_ref::<process::UnconfirmedTermination>().is_some() { return Err(e); }
                                tracing::warn!(error=%format!("{e:#}"), "coordinator failed; retrying without releasing pending work");
                                for id in pass.keys() { schedule.retry(id, interval); }
                                for (_, reply) in std::mem::take(&mut manual_pass) {
                                    let _ = reply.send(Err(DreamRejection::BoardUnavailable));
                                }
                            }
                        }
                    }
                    outcome = workers.join_next(), if !workers.is_empty() => {
                        let (assignment, result) = outcome.context("worker disappeared")??;
                        let id = assignment.project_id.clone();
                        let failed = result.is_err();
                        state.finish(assignment, result)?;
                        if state.pending.contains_key(&id) {
                            dreams.record_story_work(&id)
                                .with_context(|| format!("{id}: record story activity for dreams"))?;
                        }
                        diagnostics.worker_finished(&id, state.pending.get(&id).map(|c| c.report.outcome), failed);
                        schedule.wake(&id);
                        coalesce_until = Instant::now() + Duration::from_millis(100);
                    }
                    outcome = dream_workers.join_next(), if !dream_workers.is_empty() => {
                        let (id, result) = outcome.context("dream worker disappeared")??;
                        diagnostics.dream_finished(&id, result?);
                        schedule.resume(&id);
                    }
                    outcome = manager_workers.join_next(), if !manager_workers.is_empty() => {
                        let (id, result) = outcome.context("manager disappeared")??;
                        if let Err(error) = &result {
                            if error.downcast_ref::<process::UnconfirmedTermination>().is_some() {
                                return Err(result.unwrap_err());
                            }
                            tracing::warn!(project=%id, error=%format!("{error:#}"), "manager failed");
                        }
                        diagnostics.manager_finished(&id, result.is_ok());
                        schedule.resume(&id);
                    }
                    observation = poll_results.recv(), if !polls.is_empty() => {
                        if let Some((id, observation)) = observation {
                            match observation {
                                Ok(fingerprint) => {
                                    let changed = schedule.observe(&id, fingerprint);
                                    diagnostics.polled(&id, changed, false);
                                }
                                Err(e) => {
                                    diagnostics.polled(&id, false, true);
                                    tracing::warn!(project=%id, error=%format!("{e:#}"), "board poll failed; retaining last observation and retrying");
                                }
                            }
                        } else {
                            anyhow::bail!("board poll result channel closed unexpectedly");
                        }
                    }
                    outcome = polls.join_next(), if !polls.is_empty() => {
                        outcome.context("board poller disappeared")??;
                        anyhow::bail!("board poller stopped unexpectedly");
                    }
                    _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if coordinator.is_empty() && deadline.is_some() => {}
                }
            }
            Ok(())
        }.await;
        // Always stop and reap agents before dropping repository locks, including errors.
        stop.cancel();
        while let Some(outcome) = workers.join_next().await {
            record_shutdown(outcome.map(|(_, report)| report.map(|_| ())), &mut result);
        }
        while let Some(outcome) = dream_workers.join_next().await {
            record_shutdown(outcome.map(|(_, result)| result.map(|_| ())), &mut result);
        }
        while let Some(outcome) = manager_workers.join_next().await {
            record_shutdown(outcome.map(|(_, result)| result), &mut result);
        }
        while let Some(outcome) = coordinator.join_next().await {
            record_shutdown(outcome.map(|update| update.map(|_| ())), &mut result);
        }
        while let Some(outcome) = polls.join_next().await {
            if let Err(e) = outcome
                && result.is_ok()
            {
                result = Err(e.into());
            }
        }
        // Idle/slow HTTP clients must not delay daemon shutdown.
        server.shutdown().await;
        notifications.shutdown().await;
        tracing::info!("maistro stopped; story sources will drive recovery on next start");
        result
    }

    fn start_manager(
        &self,
        project: &crate::config::Project,
        prompt: Result<String>,
        schedule: &mut Schedule,
        diagnostics: &mut Status,
        workers: &mut JoinSet<(String, Result<()>)>,
        stop: &CancellationToken,
    ) {
        schedule.pause(&project.id);
        diagnostics.manager_started(project, &self.config.agents);
        let project = project.clone();
        let agents = self.agents.clone();
        let cancel = stop.child_token();
        workers.spawn(async move {
            let result = match prompt {
                Ok(prompt) => agents.manage(&project, &prompt, &cancel).await,
                Err(error) => Err(error),
            };
            (project.id, result)
        });
    }

    fn apply(
        &self,
        update: Coordination,
        state: &mut State,
        workers: &mut JoinSet<(Assignment, Result<Report>)>,
        stop: &CancellationToken,
        diagnostics: &mut Status,
    ) -> Result<()> {
        for note in update.notes {
            tracing::info!(note, "coordinator");
        }
        for story in update.cancel {
            state.cancel(&story);
            if state.active.contains_key(&story.project_id) {
                diagnostics.cancelling(&story.project_id);
            } else {
                diagnostics.released(&story.project_id, false);
            }
        }
        for c in state
            .pending
            .values()
            .filter(|c| update.acknowledged.contains(&c.id))
        {
            diagnostics.released(&c.story.project_id, true);
        }
        state
            .pending
            .retain(|_, c| !update.acknowledged.contains(&c.id));
        for assignment in update.assignments {
            ensure!(
                !state.busy(&assignment.project_id),
                "attempted overlapping project work"
            );
            let project = self
                .config
                .projects
                .iter()
                .find(|p| p.id == assignment.project_id && p.enabled)
                .context("assignment refers to unknown project")?
                .clone();
            let cancel = stop.child_token();
            state.active.insert(
                project.id.clone(),
                Active {
                    story: (&assignment).into(),
                    mode: assignment.effective_mode(project.mode),
                    cancel: cancel.clone(),
                    started: Instant::now(),
                },
            );
            diagnostics.claim_accepted(&assignment);
            diagnostics.worker_started(&assignment);
            tracing::info!(project=%project.id, story=%assignment.story_id, recovery=assignment.recovery, "dispatching story");
            let agents = self.agents.clone();
            workers.spawn(async move {
                let result = agents.work(&project, &assignment, &cancel).await;
                (assignment, result)
            });
        }
        Ok(())
    }
}

async fn notify_finished(client: reqwest::Client, mut url: reqwest::Url, counts: Counts) {
    use std::fmt::Write as _;

    let mut body = String::from("All work finished");
    for (label, count) in [
        ("Review", counts.review),
        ("Backlog", counts.backlog),
        ("Blocked", counts.blocked),
    ] {
        if count > 0 {
            write!(body, "\n{label}: {count}").unwrap();
        }
    }
    let parameters: Vec<_> = url
        .query_pairs()
        .filter(|(name, _)| !matches!(name.as_ref(), "title" | "body" | "iconUrl"))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(parameters)
        .append_pair("title", "Maistro")
        .append_pair("body", &body)
        .append_pair(
            "iconUrl",
            "https://placehold.co/512x512/234c7b/d8ecff.png?text=M",
        );
    // The webhook URL is a credential. Keep it and any response body out of logs.
    match client.post(url).send().await {
        Ok(response) if response.status().is_success() => {
            tracing::info!("sent work finished notification")
        }
        Ok(response) => {
            tracing::warn!(status = %response.status(), "work finished notification rejected")
        }
        Err(error) => {
            tracing::warn!(error = %error.without_url(), "work finished notification failed")
        }
    }
}

async fn run_dreams(
    agents: &AgentRunner,
    project: &crate::config::Project,
    tasks: Vec<Dream>,
    token_file: &Path,
    cancel: &CancellationToken,
) -> Result<bool> {
    tracing::info!(project=%project.id, dreams=tasks.len(), "dream phase started");
    let mut completed = true;
    let mut committed = false;
    for dream in tasks {
        if cancel.is_cancelled() {
            completed = false;
            break;
        }
        tracing::info!(project=%project.id, dream=%dream.name, "dispatching dream worker");
        match agents.dream(project, &dream, cancel).await {
            Ok(report) => {
                completed &= report.outcome == Outcome::Completed;
                committed |= report.commit.is_some();
                tracing::info!(project=%project.id, dream=%dream.name, outcome=?report.outcome, summary=%report.summary, tests=?report.tests, commit=?report.commit, "dream finished");
            }
            Err(error) => {
                if error
                    .downcast_ref::<process::UnconfirmedTermination>()
                    .is_some()
                {
                    return Err(error);
                }
                completed = false;
                tracing::warn!(project=%project.id, dream=%dream.name, error=%format!("{error:#}"), "dream worker failed");
            }
        }
    }
    if completed && committed && project.mode == Mode::Pr && !cancel.is_cancelled() {
        match github::publish_dream_pr(project, token_file, cancel).await {
            Ok(Some(url)) => tracing::info!(project=%project.id, %url, "dream pull request ready"),
            Ok(None) => (),
            Err(error) => {
                if error
                    .downcast_ref::<process::UnconfirmedTermination>()
                    .is_some()
                {
                    return Err(error);
                }
                completed = false;
                tracing::warn!(project=%project.id, error=%format!("{error:#}"), "dream pull request failed");
            }
        }
    }
    tracing::info!(project=%project.id, completed, "dream phase finished");
    Ok(completed)
}

fn record_shutdown(outcome: Result<Result<()>, tokio::task::JoinError>, result: &mut Result<()>) {
    let error = match outcome {
        Err(e) => Some(anyhow::Error::from(e)),
        Ok(Err(e))
            if e.downcast_ref::<process::UnconfirmedTermination>()
                .is_some() =>
        {
            Some(e)
        }
        _ => None, // Ordinary cancellation is expected during shutdown.
    };
    if let Some(e) = error {
        tracing::error!(error=%e, "agent shutdown failed");
        if result.is_ok() {
            *result = Err(e);
        }
    }
}

async fn git_output(repo: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo).args(args);
    process::checked(cmd, Duration::from_secs(15)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active() -> (State, Assignment) {
        let a = Assignment {
            project_id: "p".into(),
            story_id: "s".into(),
            title: "Story".into(),
            story_url: None,
            context: "Requirements".into(),
            recovery: false,
            pr: None,
        };
        let mut state = State::default();
        state.active.insert(
            a.project_id.clone(),
            Active {
                story: (&a).into(),
                mode: Mode::Master,
                cancel: CancellationToken::new(),
                started: Instant::now(),
            },
        );
        (state, a)
    }

    #[test]
    fn cancellation_arriving_after_worker_completion_discards_the_pending_result() {
        let (mut state, a) = active();
        state
            .finish(a.clone(), Ok(Report::blocked("An outcome".into())))
            .unwrap();
        assert!(state.snapshot().busy("p"));
        state.cancel(&StoryRef::from(&a));
        assert!(!state.snapshot().busy("p"));
    }

    #[test]
    fn cancellation_keeps_slot_until_process_stops_and_does_not_report_blocked() {
        let (mut state, a) = active();
        state.cancel(&StoryRef::from(&a));
        assert!(state.snapshot().busy("p"));
        state
            .finish(a, Err(anyhow::anyhow!("subprocess cancelled")))
            .unwrap();
        assert!(!state.snapshot().busy("p"));
    }
}
