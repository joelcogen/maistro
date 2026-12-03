//! Ephemeral display observations. This module has no agent or board client.
use crate::{
    config::{Agents, Config, Mode, Project},
    dream,
    model::{Assignment, Outcome},
};
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{Method, StatusCode, Uri},
    response::Response,
    routing::post,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub ready: u64,
    pub in_progress: u64,
    pub blocked: u64,
    pub review: u64,
    pub backlog: u64,
    pub done: u64,
}
impl Counts {
    pub(crate) fn queue_empty(self) -> bool {
        self.ready == 0 && self.in_progress == 0
    }

    fn add(&mut self, other: Self) {
        self.ready = self.ready.saturating_add(other.ready);
        self.in_progress = self.in_progress.saturating_add(other.in_progress);
        self.blocked = self.blocked.saturating_add(other.blocked);
        self.review = self.review.saturating_add(other.review);
        self.backlog = self.backlog.saturating_add(other.backlog);
        self.done = self.done.saturating_add(other.done);
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadState {
    Complete,
    Partial,
    Failed,
    NotRead,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoEligibleWork,
    Dependencies,
    Occupied,
    ReadFailed,
    AmbiguousBoard,
    IncompleteRead,
    ClaimFailed,
    RequirementsBlocked,
    UpdateFailed,
    WorkSelected,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardRead {
    pub project_id: String,
    pub counts: Option<Counts>,
    pub read: ReadState,
    pub reason: Reason,
    /// The assigned story's contribution to these exact complete-read counts.
    pub counted_assignment: Option<CountedAssignment>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountedAssignment {
    pub story_id: String,
    pub status: CountedStatus,
}
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CountedStatus {
    Ready,
    InProgress,
}
#[derive(Clone, Debug, Serialize)]
pub struct Observation {
    pub counts: Option<Counts>,
    /// Read occurred during this coordinator pass; receipt is not a board timestamp.
    pub read_started_at: Option<u64>,
    pub received_at: Option<u64>,
    pub stale: bool,
    pub last_read: ReadState,
    pub reason: Option<Reason>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Activity {
    pub state: &'static str,
    /// Requested effort only; not an observation of the provider's runtime choice.
    pub configured_effort: Option<String>,
    pub configured_model: String,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub elapsed_seconds: u64,
    pub latest_event: &'static str,
    pub last_error: Option<&'static str>,
    #[serde(skip)]
    clock: Option<Instant>,
}
impl Activity {
    fn new(
        state: &'static str,
        configured_effort: Option<String>,
        configured_model: String,
    ) -> Self {
        Self {
            state,
            configured_effort,
            configured_model,
            started_at: None,
            finished_at: None,
            elapsed_seconds: 0,
            latest_event: "Not started in this process",
            last_error: None,
            clock: None,
        }
    }
    fn for_manager(project: &Project, agents: &Agents) -> Self {
        Self::new(
            if project.enabled { "idle" } else { "disabled" },
            project.manager_effort(agents).map(str::to_owned),
            project
                .manager_model(agents)
                .unwrap_or("default")
                .to_owned(),
        )
    }
    fn start(&mut self, state: &'static str) {
        let last_error = self.last_error;
        *self = Self::new(
            state,
            self.configured_effort.take(),
            std::mem::take(&mut self.configured_model),
        );
        self.last_error = last_error;
        self.started_at = Some(now());
        self.clock = Some(Instant::now());
    }
    fn finish(&mut self, state: &'static str, event: &'static str) {
        self.refresh();
        self.clock = None;
        self.finished_at = Some(now());
        self.state = state;
        self.latest_event = event;
    }
    fn refresh(&mut self) {
        if let Some(start) = self.clock {
            self.elapsed_seconds = start.elapsed().as_secs();
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Story {
    pub id: String,
    pub title: String,
    pub url: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ProjectStatus {
    pub id: String,
    pub enabled: bool,
    pub mode: Mode,
    pub board_url: Option<String>,
    pub story: Option<Story>,
    pub worker: Activity,
    pub has_dreams: bool,
    pub has_manager_prompt: bool,
    pub manager: Option<Activity>,
    pub last_outcome: Option<Outcome>,
    pub observation: Observation,
    pub polling: Polling,
}
#[derive(Clone, Debug, Serialize)]
pub struct Polling {
    pub method: &'static str,
    pub last_poll_at: Option<u64>,
    pub last_change_at: Option<u64>,
    pub dirty: bool,
    pub last_error: Option<&'static str>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Overall {
    /// Sum of known observations, explicitly a subtotal when coverage is incomplete.
    pub counts: Option<Counts>,
    pub observed_projects: usize,
    pub total_projects: usize,
    pub stale: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct StatusSnapshot {
    pub started_at: u64,
    pub generated_at: u64,
    pub uptime_seconds: u64,
    pub coordinator: Activity,
    pub projects: Vec<ProjectStatus>,
    pub overall: Overall,
}
pub struct Status {
    view: StatusSnapshot,
    started: Instant,
    /// Complete observations from this pass, consumed once at accepted dispatch.
    claim_reads: HashMap<String, Option<CountedAssignment>>,
}
impl Status {
    pub fn new(config: &Config) -> Self {
        let projects = config
            .projects
            .iter()
            .map(|p| ProjectStatus {
                id: p.id.clone(),
                enabled: p.enabled,
                mode: p.mode,
                board_url: p.board_url().and_then(safe_url),
                story: None,
                worker: Activity::new(
                    if p.enabled { "idle" } else { "disabled" },
                    p.worker_effort(&config.agents).map(str::to_owned),
                    p.worker(&config.agents).unwrap_or("default").to_owned(),
                ),
                has_dreams: false,
                has_manager_prompt: false,
                manager: None,
                last_outcome: None,
                polling: Polling {
                    method: if p.is_shortcut() && !p.shortcut_api() {
                        "coordinator"
                    } else {
                        "rust"
                    },
                    last_poll_at: None,
                    last_change_at: None,
                    dirty: p.enabled,
                    last_error: None,
                },
                observation: Observation {
                    counts: None,
                    read_started_at: None,
                    received_at: None,
                    stale: false,
                    last_read: ReadState::NotRead,
                    reason: None,
                },
            })
            .collect();
        let mut status = Self {
            started: Instant::now(),
            claim_reads: HashMap::new(),
            view: StatusSnapshot {
                started_at: now(),
                generated_at: now(),
                uptime_seconds: 0,
                coordinator: Activity::new(
                    "idle",
                    config.agents.coordinator_effort.clone(),
                    config.agents.coordinator().unwrap_or("default").to_owned(),
                ),
                projects,
                overall: Overall {
                    counts: None,
                    observed_projects: 0,
                    total_projects: config.projects.len(),
                    stale: false,
                },
            },
        };
        if config.status.enabled {
            status.refresh_project_actions(config);
        }
        status
    }
    pub fn snapshot(&self) -> StatusSnapshot {
        let mut view = self.view.clone();
        view.generated_at = now();
        view.uptime_seconds = self.started.elapsed().as_secs();
        view.coordinator.refresh();
        for p in &mut view.projects {
            p.worker.refresh();
            if let Some(manager) = &mut p.manager {
                manager.refresh();
            }
        }
        let mut total = Counts::default();
        for p in &view.projects {
            if let Some(counts) = p.observation.counts {
                total.add(counts);
                view.overall.observed_projects += 1;
            }
            view.overall.stale |= p.observation.stale;
        }
        if view.overall.observed_projects > 0 {
            view.overall.counts = Some(total);
        }
        view
    }
    pub(crate) fn drained_story_counts(&self) -> Option<Counts> {
        let mut total = Counts::default();
        for project in self.view.projects.iter().filter(|p| p.enabled) {
            if project.observation.stale || project.polling.last_error.is_some() {
                return None;
            }
            let counts = project.observation.counts?;
            if !counts.queue_empty() {
                return None;
            }
            total.add(counts);
        }
        Some(total)
    }
    pub fn coordinator_started(&mut self) {
        self.claim_reads.clear();
        self.view.coordinator.start("reading_boards");
        self.view.coordinator.latest_event = "Coordination pass running";
    }
    pub fn coordinator_finished_for(&mut self, reads: Option<&[BoardRead]>, selected: &[String]) {
        self.claim_reads.clear();
        self.view.coordinator.finish(
            "idle",
            if reads.is_some() {
                "Coordination pass completed"
            } else {
                "Coordinator failed; retry scheduled. See private daemon logs for details"
            },
        );
        self.view.coordinator.last_error = if reads.is_none() {
            Some("Coordinator failed; see private daemon logs")
        } else {
            None
        };
        for p in self
            .view
            .projects
            .iter_mut()
            .filter(|p| p.enabled && selected.contains(&p.id))
        {
            let matching: Vec<_> = reads
                .unwrap_or_default()
                .iter()
                .filter(|r| r.project_id == p.id)
                .collect();
            let o = &mut p.observation;
            // Missing or duplicate observations are never interpreted as zero/success.
            let read = if matching.len() == 1 {
                Some(matching[0])
            } else {
                None
            };
            o.last_read = read.map_or(ReadState::Failed, |r| r.read);
            o.reason = Some(read.map_or(Reason::ReadFailed, |r| r.reason));
            if let Some(r) = read.filter(|r| r.read == ReadState::Complete && r.counts.is_some()) {
                self.claim_reads
                    .insert(p.id.clone(), r.counted_assignment.clone());
                o.counts = r.counts;
                o.read_started_at = self.view.coordinator.started_at;
                o.received_at = Some(now());
                o.stale = false;
            } else {
                o.stale = true;
            }
        }
    }
    pub fn claim_accepted(&mut self, a: &Assignment) {
        let Some(counted) = self.claim_reads.remove(&a.project_id) else {
            // Unknown or retained stale totals cannot be adjusted reliably.
            return;
        };
        if a.recovery {
            return; // Confirming existing In Progress work is not a transition.
        }
        let o = &mut self.project(&a.project_id).observation;
        let Some(counted) = counted.filter(|c| c.story_id == a.story_id) else {
            o.stale = true;
            return;
        };
        let Some(counts) = o.counts.as_mut() else {
            return;
        };
        match counted.status {
            CountedStatus::Ready => {
                if let Some((ready, in_progress)) = counts
                    .ready
                    .checked_sub(1)
                    .zip(counts.in_progress.checked_add(1))
                {
                    counts.ready = ready;
                    counts.in_progress = in_progress;
                } else {
                    o.stale = true;
                }
            }
            CountedStatus::InProgress => {} // The complete read already includes the claim.
        }
    }
    pub fn polled(&mut self, id: &str, changed: bool, failed: bool) {
        let p = &mut self.project(id).polling;
        p.last_poll_at = Some(now());
        if changed {
            p.last_change_at = Some(now());
        }
        p.last_error = failed
            .then_some("Board poll failed; last fingerprint retained. See private daemon logs");
    }
    pub fn poll_dirty(&mut self, id: &str, dirty: bool) {
        self.project(id).polling.dirty = dirty;
    }
    fn project(&mut self, id: &str) -> &mut ProjectStatus {
        self.view
            .projects
            .iter_mut()
            .find(|p| p.id == id)
            .expect("configured project")
    }
    pub fn worker_started(&mut self, a: &Assignment) {
        let p = self.project(&a.project_id);
        p.story = Some(Story {
            id: a.story_id.clone(),
            title: a.title.chars().take(240).collect(),
            url: a.story_url.as_deref().and_then(safe_url),
        });
        p.worker.start("active");
        p.worker.latest_event = if a.recovery {
            "Recovering interrupted work"
        } else {
            "Working on assigned story"
        };
    }
    pub fn dream_started(&mut self, id: &str) {
        let worker = &mut self.project(id).worker;
        worker.start("dreaming");
        worker.latest_event = "Running dreams";
        worker.last_error = None;
    }
    pub fn dream_finished(&mut self, id: &str, completed: bool) {
        let worker = &mut self.project(id).worker;
        worker.finish("idle", "Dream phase finished");
        worker.last_error = (!completed).then_some("Dream phase failed; see private daemon logs");
    }
    pub(crate) fn refresh_project_actions(&mut self, config: &Config) {
        for project in &config.projects {
            let status = self.project(&project.id);
            status.has_dreams = project.enabled && dream::has_dreams(&project.repo);
            let prompt = project.manager_prompt();
            status.has_manager_prompt = project.enabled && matches!(prompt, Ok(Some(_)));
            let manager = &mut status.manager;
            if manager
                .as_ref()
                .is_some_and(|activity| activity.state == "managing")
            {
                continue;
            }
            if matches!(prompt, Ok(None)) {
                *manager = None;
            } else {
                manager.get_or_insert_with(|| Activity::for_manager(project, &config.agents));
            }
        }
    }
    pub(crate) fn manager_started(&mut self, project: &Project, agents: &Agents) {
        let manager = self
            .project(&project.id)
            .manager
            .get_or_insert_with(|| Activity::for_manager(project, agents));
        manager.start("managing");
        manager.latest_event = "Manager running";
        manager.last_error = None;
    }
    pub fn manager_finished(&mut self, id: &str, completed: bool) {
        let manager = self.project(id).manager.as_mut().unwrap();
        manager.finish(
            "idle",
            if completed {
                "Manager finished"
            } else {
                "Manager failed"
            },
        );
        manager.last_error = (!completed).then_some("Manager failed; see private daemon logs");
    }
    pub fn worker_finished(&mut self, id: &str, outcome: Option<Outcome>, failed: bool) {
        if outcome.is_some() {
            self.project(id).last_outcome = outcome;
        }
        self.project(id).worker.finish(
            if outcome.is_some() {
                "pending_update"
            } else {
                "idle"
            },
            match (outcome, failed) {
                (None, _) => "Worker stopped after board cancellation",
                (_, true) => {
                    "Worker process failed; blocked result awaiting board. See private daemon logs"
                }
                (Some(Outcome::Completed), _) => "Completed; awaiting board recording",
                (Some(Outcome::Blocked), _) => "Worker reported blocked; awaiting board recording",
            },
        );
        self.project(id).worker.last_error = if failed && outcome.is_some() {
            Some("Worker process failed; see private daemon logs")
        } else {
            None
        };
        if outcome.is_none() {
            self.project(id).story = None;
        }
    }
    pub fn cancelling(&mut self, id: &str) {
        let p = self.project(id);
        p.worker.state = "stopping";
        p.worker.latest_event = "Board revoked work; stopping worker";
    }
    pub fn released(&mut self, id: &str, recorded: bool) {
        let p = self.project(id);
        p.worker.state = "idle";
        p.worker.latest_event = if recorded {
            match p.last_outcome {
                Some(Outcome::Completed) => "Completed result reconciled with board",
                Some(Outcome::Blocked) => "Blocked result reconciled with board",
                None => "Result reconciled with board",
            }
        } else {
            "Pending result discarded after board cancellation"
        };
        p.story = None;
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn safe_url(value: &str) -> Option<String> {
    let uri: Uri = value.parse().ok()?;
    (matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
        && !value.contains(['\\', '\n', '\r'])
        && value.len() <= 2048)
        .then(|| value.to_owned())
}

pub type Published = watch::Receiver<Arc<StatusSnapshot>>;

pub(crate) enum DreamRejection {
    UnknownProject,
    Disabled,
    Busy,
    AlreadyRequested,
    StoriesQueued,
    BoardUnavailable,
    BoardChanged,
    Ineligible,
    DiscoveryFailed,
}

pub(crate) type DreamReply = oneshot::Sender<Result<(), DreamRejection>>;

pub(crate) struct DreamRequest {
    pub project_id: String,
    pub reply: DreamReply,
}

#[derive(Clone)]
struct DreamApi {
    requests: mpsc::Sender<DreamRequest>,
    stop: CancellationToken,
}

pub(crate) enum ManagerRejection {
    UnknownProject,
    Disabled,
    NotConfigured,
    Busy,
}

pub(crate) struct ManagerRequest {
    pub project_id: String,
    pub reply: oneshot::Sender<Result<(), ManagerRejection>>,
}

#[derive(Clone)]
struct ManagerApi {
    requests: mpsc::Sender<ManagerRequest>,
    stop: CancellationToken,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectInput {
    project_id: String,
}

pub async fn bind(port: u16) -> Result<TcpListener> {
    TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("cannot bind status server to 127.0.0.1:{port}"))
}
pub(crate) async fn serve(
    listener: TcpListener,
    status: Published,
    requests: mpsc::Sender<DreamRequest>,
    manager_requests: mpsc::Sender<ManagerRequest>,
    stop: CancellationToken,
) -> Result<()> {
    let dream = post(dream_request).with_state(DreamApi {
        requests,
        stop: stop.clone(),
    });
    let manager = post(manager_request).with_state(ManagerApi {
        requests: manager_requests,
        stop: stop.clone(),
    });
    let app = Router::new()
        .route("/api/dream", dream.layer(DefaultBodyLimit::max(4096)))
        .route("/api/manager", manager.layer(DefaultBodyLimit::max(4096)))
        .fallback(handle)
        .with_state(status);
    axum::serve(listener, app)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await?;
    Ok(())
}

async fn dream_request(
    State(api): State<DreamApi>,
    input: Result<Json<ProjectInput>, JsonRejection>,
) -> Response {
    let Json(input) = match input {
        Ok(input) => input,
        Err(error) => {
            return action_response(error.status(), "Send a JSON body with a project_id.");
        }
    };
    let (reply, result) = oneshot::channel();
    let request = DreamRequest {
        project_id: input.project_id,
        reply,
    };
    let result = if api.requests.try_send(request).is_ok() {
        tokio::select! {
            _ = api.stop.cancelled() => None,
            result = result => result.ok(),
        }
    } else {
        None
    };
    use DreamRejection::*;
    let (code, message) = match result {
        Some(Ok(())) => (StatusCode::ACCEPTED, "Dreaming started."),
        Some(Err(UnknownProject)) => (StatusCode::NOT_FOUND, "Project not found."),
        Some(Err(Disabled)) => (StatusCode::CONFLICT, "This project is disabled."),
        Some(Err(Busy)) => (
            StatusCode::CONFLICT,
            "This project already has active work or a pending result.",
        ),
        Some(Err(AlreadyRequested)) => {
            (StatusCode::CONFLICT, "A dream request is already pending.")
        }
        Some(Err(StoriesQueued)) => (
            StatusCode::CONFLICT,
            "There are Ready or In Progress stories.",
        ),
        Some(Err(BoardUnavailable)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not confirm a complete board read. Try again.",
        ),
        Some(Err(BoardChanged)) => (
            StatusCode::CONFLICT,
            "The project changed during the board check. Try again.",
        ),
        Some(Err(Ineligible)) => (
            StatusCode::CONFLICT,
            "Dreaming requires dream files and new dream input or story activity. Only one phase can start per day.",
        ),
        Some(Err(DiscoveryFailed)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read dream files. See private daemon logs.",
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Dream requests are currently unavailable. Try again.",
        ),
    };
    action_response(code, message)
}

async fn manager_request(
    State(api): State<ManagerApi>,
    input: Result<Json<ProjectInput>, JsonRejection>,
) -> Response {
    let Json(input) = match input {
        Ok(input) => input,
        Err(error) => {
            return action_response(error.status(), "Send a JSON body with a project_id.");
        }
    };
    let (reply, result) = oneshot::channel();
    let request = ManagerRequest {
        project_id: input.project_id,
        reply,
    };
    let result = if api.requests.try_send(request).is_ok() {
        tokio::select! {
            _ = api.stop.cancelled() => None,
            result = result => result.ok(),
        }
    } else {
        None
    };
    use ManagerRejection::*;
    let (code, message) = match result {
        Some(Ok(())) => (StatusCode::ACCEPTED, "Manager started."),
        Some(Err(UnknownProject)) => (StatusCode::NOT_FOUND, "Project not found."),
        Some(Err(Disabled)) => (StatusCode::CONFLICT, "This project is disabled."),
        Some(Err(NotConfigured)) => (StatusCode::CONFLICT, "This project has no manager prompt."),
        Some(Err(Busy)) => (
            StatusCode::CONFLICT,
            "This project is busy. Try again when it is idle.",
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Manager requests are currently unavailable. Try again.",
        ),
    };
    action_response(code, message)
}

fn action_response(code: StatusCode, message: &'static str) -> Response {
    status_response(
        Method::POST,
        code,
        "text/plain; charset=utf-8",
        Bytes::from_static(message.as_bytes()),
    )
}

async fn handle(State(status): State<Published>, method: Method, uri: Uri) -> Response {
    let (code, content_type, body) = if method != Method::GET && method != Method::HEAD {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"GET or HEAD only"),
        )
    } else {
        match uri.path() {
            "/" => (
                StatusCode::OK,
                "text/html; charset=utf-8",
                Bytes::from_static(include_bytes!("status.html")),
            ),
            "/status.js" => (
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                Bytes::from_static(include_bytes!("status.js")),
            ),
            "/status.css" => (
                StatusCode::OK,
                "text/css; charset=utf-8",
                Bytes::from_static(include_bytes!("status.css")),
            ),
            "/vendor/tabler-1.7.5/tabler.min.css" => (
                StatusCode::OK,
                "text/css; charset=utf-8",
                Bytes::from_static(include_bytes!("vendor/tabler-1.7.5/tabler.min.css")),
            ),
            "/vendor/tabler-1.7.5/LICENSE" => (
                StatusCode::OK,
                "text/plain; charset=utf-8",
                Bytes::from_static(include_bytes!("vendor/tabler-1.7.5/LICENSE")),
            ),
            "/favicon.svg" => (
                StatusCode::OK,
                "image/svg+xml",
                Bytes::from_static(include_bytes!("favicon.svg")),
            ),
            "/api/status" => {
                // Drop the watch borrow before serialization or network I/O.
                let snapshot = status.borrow().clone();
                (
                    StatusCode::OK,
                    "application/json",
                    Bytes::from(serde_json::to_vec(&*snapshot).expect("status serializes")),
                )
            }
            _ => (
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                Bytes::from_static(b"Not found"),
            ),
        }
    };
    status_response(method, code, content_type, body)
}

fn status_response(method: Method, code: StatusCode, content_type: &str, body: Bytes) -> Response {
    let mut response = Response::builder().status(code)
        .header("Content-Type", content_type).header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'")
        .header("Content-Length", body.len());
    if code == StatusCode::METHOD_NOT_ALLOWED {
        response = response.header("Allow", "GET, HEAD");
    }
    response
        .body(if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(body)
        })
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> Config {
        toml::from_str(
            r#"
            [[projects]]
            id = "a"
            repo = "/private/checkout"
            appflowy_page = "private board context"
            mode = "master"
            base_branch = "master"
            [[projects]]
            id = "b"
            repo = "/private/other"
            appflowy_page = "Other"
            mode = "pr"
            base_branch = "main"
            [[projects]]
            id = "disabled"
            enabled = false
            repo = "/private/disabled"
            appflowy_page = "Disabled"
            mode = "master"
            base_branch = "master"
        "#,
        )
        .unwrap()
    }
    fn finish_pass(status: &mut Status, reads: Option<&[BoardRead]>) {
        status.coordinator_finished_for(reads, &["a".into(), "b".into()]);
    }

    fn read(project: &str, state: ReadState, counts: Option<Counts>) -> BoardRead {
        BoardRead {
            project_id: project.into(),
            read: state,
            counts,
            reason: Reason::NoEligibleWork,
            counted_assignment: None,
        }
    }
    fn assignment(project: &str) -> Assignment {
        Assignment {
            project_id: project.into(),
            story_id: "story-id".into(),
            title: "<img src=x onerror=alert(1)>".into(),
            story_url: Some("javascript:alert(1)".into()),
            context: "SECRET prompt and requirements".into(),
            recovery: false,
            pr: None,
        }
    }
    fn claim_read(counts: Counts, counted_status: CountedStatus) -> BoardRead {
        let mut r = read("a", ReadState::Complete, Some(counts));
        r.counted_assignment = Some(CountedAssignment {
            story_id: assignment("a").story_id,
            status: counted_status,
        });
        r
    }

    #[test]
    fn project_actions_follow_checkout_files() {
        use std::{fs, os::unix::fs::symlink};

        let repo = tempfile::tempdir().unwrap();
        let mut config = config();
        config.status.enabled = true;
        config.projects[0].repo = repo.path().to_owned();
        let mut status = Status::new(&config);
        assert!(!status.snapshot().projects[0].has_dreams);
        assert!(!status.snapshot().projects[0].has_manager_prompt);

        let dreams = repo.path().join("dreams");
        fs::create_dir(&dreams).unwrap();
        status.refresh_project_actions(&config);
        assert!(!status.snapshot().projects[0].has_dreams);

        fs::write(dreams.join("ignored.txt"), "not a dream").unwrap();
        fs::create_dir(dreams.join("directory.md")).unwrap();
        let link = dreams.join("linked.md");
        symlink("../instructions.md", &link).unwrap();
        let prompt = repo.path().join("maistro-manager.md");
        fs::write(&prompt, " \n").unwrap();
        status.refresh_project_actions(&config);
        assert!(!status.snapshot().projects[0].has_dreams);
        assert!(!status.snapshot().projects[0].has_manager_prompt);

        fs::write(repo.path().join("instructions.md"), "A dream").unwrap();
        fs::write(&prompt, "A manager prompt").unwrap();
        status.refresh_project_actions(&config);
        assert!(status.snapshot().projects[0].has_dreams);
        assert!(status.snapshot().projects[0].has_manager_prompt);

        status.manager_started(&config.projects[0], &config.agents);
        fs::remove_file(link).unwrap();
        fs::remove_file(prompt).unwrap();
        status.refresh_project_actions(&config);
        let snapshot = status.snapshot();
        let project = &snapshot.projects[0];
        assert!(!project.has_dreams);
        assert!(!project.has_manager_prompt);
        assert_eq!(project.manager.as_ref().unwrap().state, "managing");
    }

    #[test]
    fn configured_models_and_efforts_survive_status_transitions() {
        let mut config = config();
        config.agents.coordinator = Some("custom-coordinator".into());
        config.agents.coordinator_effort = Some("medium".into());
        config.agents.worker = Some("custom-worker".into());
        config.agents.worker_effort = Some("high".into());
        config.projects[0].worker = Some("project-worker".into());
        config.projects[0].worker_effort = Some("low".into());
        let mut status = Status::new(&config);
        status.coordinator_started();
        status.worker_started(&assignment("a"));
        let active = status.snapshot();
        finish_pass(&mut status, None);
        status.worker_finished("a", Some(Outcome::Completed), false);
        for snapshot in [active, status.snapshot()] {
            let view = serde_json::to_value(snapshot).unwrap();
            assert_eq!(
                view["coordinator"]["configured_model"],
                "custom-coordinator"
            );
            assert_eq!(view["coordinator"]["configured_effort"], "medium");
            for (index, model, effort) in [
                (0, "project-worker", "low"),
                (1, "custom-worker", "high"),
                (2, "custom-worker", "high"),
            ] {
                assert_eq!(view["projects"][index]["worker"]["configured_model"], model);
                assert_eq!(
                    view["projects"][index]["worker"]["configured_effort"],
                    effort
                );
            }
        }
    }

    #[test]
    fn accepted_claim_updates_project_and_overview_once_without_another_read() {
        let mut status = Status::new(&config());
        let before = Counts {
            ready: 2,
            in_progress: 0,
            blocked: 3,
            review: 4,
            backlog: 5,
            done: 6,
        };
        status.coordinator_started();
        finish_pass(
            &mut status,
            Some(&[
                claim_read(before, CountedStatus::Ready),
                read("b", ReadState::Complete, Some(Counts::default())),
            ]),
        );
        assert_eq!(status.snapshot().overall.counts, Some(before));
        let received = status.snapshot().projects[0].observation.received_at;
        let expected = Counts {
            ready: 1,
            in_progress: 1,
            ..before
        };
        for _ in 0..2 {
            status.claim_accepted(&assignment("a"));
            let view = status.snapshot();
            assert_eq!(view.projects[0].observation.counts, Some(expected));
            assert_eq!(view.overall.counts, Some(expected));
            assert!(!view.overall.stale);
            assert_eq!(view.projects[0].observation.received_at, received);
        }
    }
    #[test]
    fn recovery_and_reads_already_including_claim_do_not_adjust_counts() {
        let counts = Counts {
            ready: 2,
            in_progress: 1,
            ..Counts::default()
        };
        for (recovery, counted_status) in [
            (false, CountedStatus::InProgress),
            (true, CountedStatus::Ready),
        ] {
            let mut status = Status::new(&config());
            let mut a = assignment("a");
            a.recovery = recovery;
            finish_pass(&mut status, Some(&[claim_read(counts, counted_status)]));
            status.claim_accepted(&a);
            assert_eq!(status.snapshot().overall.counts, Some(counts));
            assert!(!status.snapshot().projects[0].observation.stale);
        }
    }
    #[test]
    fn retries_replace_observations_without_reapplying_an_old_claim() {
        let mut status = Status::new(&config());
        let before = Counts {
            ready: 2,
            ..Counts::default()
        };
        let after = Counts {
            ready: 1,
            in_progress: 1,
            ..Counts::default()
        };
        let a = assignment("a");
        status.coordinator_started();
        finish_pass(
            &mut status,
            Some(&[claim_read(before, CountedStatus::Ready)]),
        );
        status.claim_accepted(&a);
        status.coordinator_started();
        finish_pass(&mut status, None);
        status.claim_accepted(&a);
        assert_eq!(status.snapshot().overall.counts, Some(after));
        assert!(status.snapshot().projects[0].observation.stale);
        // A later complete read supersedes the adjusted snapshot.
        let updated = Counts { done: 3, ..after };
        finish_pass(
            &mut status,
            Some(&[claim_read(updated, CountedStatus::InProgress)]),
        );
        assert_eq!(status.snapshot().overall.counts, Some(updated));
        assert!(!status.snapshot().projects[0].observation.stale);
        // A genuine later Ready claim of the same story can be adjusted again.
        finish_pass(
            &mut status,
            Some(&[claim_read(before, CountedStatus::Ready)]),
        );
        status.claim_accepted(&a);
        assert_eq!(status.snapshot().overall.counts, Some(after));
    }
    #[test]
    fn claims_preserve_unknown_or_stale_counts_without_a_reliable_complete_read() {
        for retained in [
            None,
            Some(Counts {
                ready: 3,
                ..Counts::default()
            }),
        ] {
            for state in [ReadState::Partial, ReadState::Failed, ReadState::NotRead] {
                let mut status = Status::new(&config());
                if let Some(counts) = retained {
                    finish_pass(
                        &mut status,
                        Some(&[claim_read(counts, CountedStatus::Ready)]),
                    );
                }
                let mut incomplete = claim_read(Counts::default(), CountedStatus::Ready);
                incomplete.read = state;
                finish_pass(&mut status, Some(&[incomplete]));
                status.claim_accepted(&assignment("a"));
                let view = status.snapshot();
                assert_eq!(view.projects[0].observation.counts, retained);
                assert_eq!(view.overall.counts, retained);
                assert!(view.projects[0].observation.stale);
            }
        }
    }
    #[test]
    fn ambiguous_or_inconsistent_claim_evidence_marks_counts_stale_without_guessing() {
        let counts = Counts {
            ready: 2,
            ..Counts::default()
        };
        let mut mismatch = claim_read(counts, CountedStatus::Ready);
        mismatch.counted_assignment.as_mut().unwrap().story_id = "another-story".into();
        for r in [
            read("a", ReadState::Complete, Some(counts)),
            mismatch,
            claim_read(Counts::default(), CountedStatus::Ready),
            claim_read(
                Counts {
                    in_progress: u64::MAX,
                    ..counts
                },
                CountedStatus::Ready,
            ),
        ] {
            let mut status = Status::new(&config());
            let expected = r.counts;
            finish_pass(&mut status, Some(&[r]));
            status.claim_accepted(&assignment("a"));
            let view = status.snapshot();
            assert_eq!(view.projects[0].observation.counts, expected);
            assert!(view.projects[0].observation.stale);
            assert!(view.overall.stale);
        }
    }
    #[test]
    fn counts_are_unknown_until_complete_and_partial_failures_retain_last_observation() {
        let mut status = Status::new(&config());
        let initial = status.snapshot();
        assert_eq!(initial.overall.counts, None);
        assert!(
            initial
                .projects
                .iter()
                .all(|p| p.observation.counts.is_none())
        );
        status.coordinator_started();
        let counts = Counts {
            ready: 3,
            in_progress: 2,
            review: 7,
            backlog: 11,
            done: 19,
            blocked: 5,
        };
        finish_pass(
            &mut status,
            Some(&[
                read("a", ReadState::Complete, Some(counts)),
                read("b", ReadState::Partial, Some(Counts::default())),
            ]),
        );
        let first = status.snapshot();
        assert_eq!(first.overall.counts, Some(counts));
        assert_eq!(first.overall.observed_projects, 1);
        assert_eq!(first.overall.total_projects, 3);
        assert!(first.projects[1].observation.counts.is_none());
        assert!(first.overall.stale);
        let received = first.projects[0].observation.received_at;
        assert!(received.is_some());
        for read_state in [ReadState::Partial, ReadState::Failed, ReadState::NotRead] {
            status.coordinator_started();
            finish_pass(
                &mut status,
                Some(&[
                    read("a", read_state, Some(Counts::default())),
                    read("b", ReadState::Complete, Some(Counts::default())),
                ]),
            );
            let view = status.snapshot();
            assert_eq!(view.projects[0].observation.counts, Some(counts));
            assert_eq!(view.projects[0].observation.received_at, received);
            assert!(view.projects[0].observation.stale);
            assert!(!view.projects[1].observation.stale);
            assert_eq!(view.overall.observed_projects, 2);
        }
        finish_pass(&mut status, None);
        assert_eq!(
            status.snapshot().projects[0].observation.counts,
            Some(counts)
        );
        status.coordinator_started();
        assert!(status.snapshot().coordinator.last_error.is_some());
        finish_pass(
            &mut status,
            Some(&[read("a", ReadState::Complete, Some(Counts::default()))]),
        );
        let view = status.snapshot();
        assert_eq!(view.projects[0].observation.counts, Some(Counts::default()));
        assert!(!view.projects[0].observation.stale);
        assert!(view.projects[1].observation.stale); // Missing observation.
        assert!(view.projects[2].observation.counts.is_none()); // Disabled.
        assert!(view.coordinator.last_error.is_none());
    }
    #[test]
    fn invalid_or_duplicate_observations_cannot_replace_counts() {
        let mut status = Status::new(&config());
        status.coordinator_started();
        finish_pass(&mut status, Some(&[read("a", ReadState::Complete, None)]));
        assert!(status.snapshot().projects[0].observation.stale);
        assert!(status.snapshot().projects[0].observation.counts.is_none());
        finish_pass(
            &mut status,
            Some(&[
                read("a", ReadState::Complete, Some(Counts::default())),
                read("a", ReadState::Complete, Some(Counts::default())),
                read("unknown", ReadState::Complete, Some(Counts::default())),
            ]),
        );
        assert_eq!(status.snapshot().overall.observed_projects, 0);
    }
    #[tokio::test]
    async fn worker_status_freezes_elapsed_time_and_excludes_private_data() {
        let mut status = Status::new(&config());
        status.worker_started(&assignment("a"));
        status.worker_started(&assignment("b"));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let active = status.snapshot();
        assert!(active.projects[0].worker.elapsed_seconds >= 1);
        status.worker_finished("a", Some(Outcome::Completed), false);
        let pending = status.snapshot();
        assert_eq!(pending.projects[0].worker.state, "pending_update");
        assert!(pending.projects[0].worker.finished_at.is_some());
        assert!(pending.projects[0].story.is_some());
        assert!(
            pending.projects[0].worker.elapsed_seconds >= active.projects[0].worker.elapsed_seconds
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(
            status.snapshot().projects[0].worker.elapsed_seconds,
            pending.projects[0].worker.elapsed_seconds
        );
        status.released("a", true);
        status.cancelling("b");
        assert_eq!(status.snapshot().projects[1].worker.state, "stopping");
        status.worker_finished("b", None, true);
        let idle = status.snapshot();
        assert_eq!(idle.projects[0].worker.state, "idle");
        assert!(idle.projects[0].worker.latest_event.contains("Completed"));
        assert!(idle.projects[0].story.is_none());
        assert!(idle.projects[1].story.is_none());
        status.worker_started(&assignment("b"));
        status.worker_finished("b", Some(Outcome::Blocked), true);
        assert!(status.snapshot().projects[1].worker.last_error.is_some());
        let json = serde_json::to_string(&status.snapshot()).unwrap();
        for private in [
            "SECRET prompt and requirements",
            "/private",
            "private board context",
        ] {
            assert!(!json.contains(private), "exposed {private}");
        }
    }
    #[test]
    fn only_safe_links_are_exposed() {
        let mut config = config();
        let mut story = assignment("a");
        for url in [
            "javascript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "//host",
            "https://user:secret@host/path",
            "https://host\\@evil/path",
        ] {
            config.projects[0].appflowy_url = Some(url.into());
            let mut status = Status::new(&config);
            story.story_url = Some(url.into());
            status.worker_started(&story);
            let project = &status.snapshot().projects[0];
            assert!(project.board_url.is_none(), "exposed board URL {url}");
            assert!(
                project.story.as_ref().unwrap().url.is_none(),
                "exposed story URL {url}"
            );
        }
        let url = "https://appflowy.example/story?id=123";
        config.projects[0].appflowy_url = Some(url.into());
        let mut status = Status::new(&config);
        story.story_url = Some(url.into());
        status.worker_started(&story);
        let project = &status.snapshot().projects[0];
        assert_eq!(project.board_url.as_deref(), Some(url));
        assert_eq!(project.story.as_ref().unwrap().url.as_deref(), Some(url));
    }
    #[tokio::test]
    async fn http_serves_status_locally_and_limits_writes_to_action_requests() {
        let listener = bind(0).await.unwrap();
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), std::net::Ipv4Addr::LOCALHOST);
        assert!(
            bind(address.port())
                .await
                .unwrap_err()
                .to_string()
                .contains("cannot bind status server to 127.0.0.1")
        );
        let initial = Arc::new(Status::new(&config()).snapshot());
        let (_sender, receiver) = watch::channel(initial.clone());
        let stop = CancellationToken::new();
        let (requests, mut queued) = mpsc::channel(1);
        let (manager_requests, _manager_queue) = mpsc::channel(1);
        let job = tokio::spawn(serve(
            listener,
            receiver,
            requests,
            manager_requests,
            stop.clone(),
        ));
        for (method, path, expected) in [
            ("HEAD", "/api/status", 200),
            ("POST", "/api/status", 405),
            ("GET", "/missing", 404),
        ] {
            let response = request(address, method, path).await;
            assert!(
                response.starts_with(&format!("HTTP/1.1 {expected}")),
                "{response}"
            );
            assert!(response.contains("cache-control: no-store"));
            assert!(response.contains("content-security-policy:"));
            if method == "HEAD" {
                assert_eq!(response.split_once("\r\n\r\n").unwrap().1, "");
            }
        }
        let response = request(address, "GET", "/").await;
        let (headers, page) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"));
        assert!(headers.contains("content-type: text/html"));
        let assets: Vec<_> = page
            .split('<')
            .filter_map(|element| element.split_once('>').map(|(tag, _)| tag))
            .filter(|tag| tag.starts_with("script") || tag.contains("rel=\"stylesheet\""))
            .map(|tag| {
                let (attribute, content_type) = if tag.starts_with("script") {
                    ("src=\"", "text/javascript")
                } else {
                    ("href=\"", "text/css")
                };
                let path = tag
                    .split_once(attribute)
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap();
                (format!("/{}", path.trim_start_matches('/')), content_type)
            })
            .collect();
        assert!(
            assets
                .iter()
                .any(|(_, content_type)| *content_type == "text/javascript")
        );
        assert!(
            assets
                .iter()
                .any(|(_, content_type)| *content_type == "text/css")
        );
        for (path, content_type) in assets {
            let response = request(address, "GET", &path).await;
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200"), "{path}: {headers}");
            assert!(headers.contains(&format!("content-type: {content_type}")));
            assert!(!body.is_empty(), "empty asset at {path}");
        }
        let response = request(address, "GET", "/api/status").await;
        let value: serde_json::Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(value["projects"][0]["id"], "a");
        assert_eq!(value["projects"][2]["worker"]["state"], "disabled");

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let endpoint = format!("http://{address}/api/dream");
        let post = || {
            client
                .post(&endpoint)
                .header(header::CONTENT_TYPE, "application/json")
                .body(r#"{"project_id":"a"}"#)
        };
        assert_eq!(
            client.get(&endpoint).send().await.unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            client.post(&endpoint).send().await.unwrap().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert!(matches!(
            queued.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        for (host, origin) in [
            (address.to_string(), format!("http://{address}")),
            (
                "maistro.tailnet.example".into(),
                "https://maistro.tailnet.example".into(),
            ),
            (
                address.to_string(),
                "https://maistro.tailnet.example".into(),
            ),
        ] {
            tokio::join!(
                async {
                    let response = post()
                        .header(header::HOST, &host)
                        .header(header::ORIGIN, &origin)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::ACCEPTED, "{host} {origin}");
                },
                async {
                    let request = queued.recv().await.unwrap();
                    assert_eq!(request.project_id, "a");
                    let _ = request.reply.send(Ok(()));
                }
            );
        }
        stop.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    async fn request(address: std::net::SocketAddr, method: &str, path: &str) -> String {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket
            .write_all(
                format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        response
    }
}
