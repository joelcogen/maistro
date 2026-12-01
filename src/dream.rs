use crate::{
    config::{Config, Project},
    model::{Coordination, Outcome},
    status::ReadState,
};
use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub(crate) const BRANCH: &str = "dreams";

pub(crate) fn parse_time(value: &str) -> Result<NaiveTime> {
    let bytes = value.as_bytes();
    ensure!(
        bytes.len() == 5
            && bytes[2] == b':'
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| i == 2 || b.is_ascii_digit()),
        "orchestrator.dream_time must be a local time in HH:MM format (00:00–23:59)"
    );
    NaiveTime::parse_from_str(value, "%H:%M")
        .context("orchestrator.dream_time must be between 00:00 and 23:59")
}

pub(crate) struct Dream {
    pub name: String,
    pub instructions: String,
}

struct Manifest {
    files: Vec<Dream>,
    fingerprints: BTreeMap<String, [u8; 32]>,
}

impl Manifest {
    fn read(repo: &Path) -> Result<Self> {
        let dir = repo.join("dreams");
        let mut files = Vec::new();
        match fs::symlink_metadata(&dir) {
            Ok(metadata) => ensure!(metadata.is_dir(), "{} must be a directory", dir.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    files,
                    fingerprints: BTreeMap::new(),
                });
            }
            Err(e) => return Err(e.into()),
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_file() || (file_type.is_symlink() && path.is_file()) {
                let name = entry.file_name().into_string().map_err(|_| {
                    anyhow::anyhow!("dream filename in {} must be UTF-8", dir.display())
                })?;
                let instructions = fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                files.push(Dream { name, instructions });
            }
        }
        files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let fingerprints = files
            .iter()
            .map(|file| {
                (
                    file.name.clone(),
                    Sha256::digest(file.instructions.as_bytes()).into(),
                )
            })
            .collect();
        Ok(Self {
            files,
            fingerprints,
        })
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Checkpoint {
    last_phase: Option<NaiveDate>,
    manifest: BTreeMap<String, [u8; 32]>,
    story_work: bool,
}

struct ProjectDreams {
    path: PathBuf,
    checkpoint: Checkpoint,
}

impl ProjectDreams {
    fn save(&mut self, checkpoint: Checkpoint) -> Result<()> {
        save_checkpoint(&self.path, &checkpoint)?;
        self.checkpoint = checkpoint;
        Ok(())
    }
}

fn read_checkpoint<T: Default + DeserializeOwned>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }
    .with_context(|| format!("read dream checkpoint {}", path.display()))
}

fn save_checkpoint(path: &Path, checkpoint: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut file, checkpoint)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub(crate) struct Phase {
    day: NaiveDate,
    manifest: Manifest,
}

pub(crate) struct Dreams {
    time: NaiveTime,
    schedule_path: PathBuf,
    last_scheduled: Option<NaiveDate>,
    projects: BTreeMap<String, ProjectDreams>,
}

impl Dreams {
    pub fn new(config: &Config) -> Result<Self> {
        let time = parse_time(&config.orchestrator.dream_time)?;
        let root = config.orchestrator.runtime_dir.join("dreams");
        fs::create_dir_all(&root)?;
        let schedule_path = root.join(".schedule.json");
        let last_scheduled = read_checkpoint(&schedule_path)?;
        let mut projects = BTreeMap::new();
        for project in config.projects.iter().filter(|p| p.enabled) {
            let path = root.join(format!("{}.json", project.id));
            let checkpoint = read_checkpoint(&path)?;
            projects.insert(project.id.clone(), ProjectDreams { path, checkpoint });
        }
        Ok(Self {
            time,
            schedule_path,
            last_scheduled,
            projects,
        })
    }

    pub fn scheduled_minute(&self, local: NaiveDateTime) -> Option<NaiveDate> {
        let time = local.time();
        (time.hour() == self.time.hour() && time.minute() == self.time.minute())
            .then_some(local.date())
    }

    pub fn take_scheduled_day(&mut self, local: NaiveDateTime) -> Result<Option<NaiveDate>> {
        let Some(day) = self
            .scheduled_minute(local)
            .filter(|day| self.last_scheduled.is_none_or(|last| last < *day))
        else {
            return Ok(None);
        };
        // A skipped check is still consumed, including across a same-minute restart.
        save_checkpoint(&self.schedule_path, &day).context("checkpoint dream schedule")?;
        self.last_scheduled = Some(day);
        Ok(Some(day))
    }

    pub fn record_story_work(&mut self, id: &str) -> Result<()> {
        let state = self.projects.get_mut(id).unwrap();
        if !state.checkpoint.story_work {
            state.save(Checkpoint {
                story_work: true,
                ..state.checkpoint.clone()
            })?;
        }
        Ok(())
    }

    pub fn prepare(&self, project: &Project, day: NaiveDate) -> Result<Option<Phase>> {
        let state = &self.projects[&project.id];
        if state.checkpoint.last_phase.is_some_and(|last| last >= day) {
            return Ok(None);
        }
        let manifest =
            Manifest::read(&project.repo).context("discover Markdown files in dreams/")?;
        let files_changed = manifest
            .fingerprints
            .iter()
            .any(|(name, digest)| state.checkpoint.manifest.get(name) != Some(digest));
        if manifest.files.is_empty() || (!state.checkpoint.story_work && !files_changed) {
            return Ok(None);
        }
        Ok(Some(Phase { day, manifest }))
    }

    pub fn start(&mut self, id: &str, phase: Phase) -> Result<Vec<Dream>> {
        let Phase { day, manifest } = phase;
        // Checkpoint before dispatch so a restart cannot replay a release or another side effect.
        self.projects.get_mut(id).unwrap().save(Checkpoint {
            last_phase: Some(day),
            manifest: manifest.fingerprints,
            story_work: false,
        })?;
        Ok(manifest.files)
    }
}

/// A complete read from this pass is required; missing, duplicate and partial
/// results cannot establish an empty queue.
pub(crate) fn empty_queue(update: &Coordination, id: &str) -> Option<bool> {
    let mut matches = update.observations.iter().filter(|o| o.project_id == id);
    let observation = matches.next()?;
    if observation.read != ReadState::Complete || matches.next().is_some() {
        return None;
    }
    let counts = observation.counts?;
    Some(counts.ready == 0 && counts.in_progress == 0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DreamReport {
    pub outcome: Outcome,
    pub summary: String,
    pub tests: Vec<String>,
    pub commit: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_is_consumed_once_in_the_configured_local_minute() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            orchestrator: crate::config::Orchestrator {
                runtime_dir: dir.path().into(),
                ..Default::default()
            },
            status: Default::default(),
            agents: Default::default(),
            projects: vec![],
        };
        let mut dreams = Dreams::new(&config).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let tomorrow = day.succ_opt().unwrap();
        assert_eq!(
            dreams
                .take_scheduled_day(day.and_hms_opt(2, 59, 59).unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            dreams
                .take_scheduled_day(day.and_hms_opt(3, 0, 0).unwrap())
                .unwrap(),
            Some(day)
        );
        assert_eq!(
            dreams
                .take_scheduled_day(day.and_hms_opt(3, 0, 1).unwrap())
                .unwrap(),
            None
        );
        let mut dreams = Dreams::new(&config).unwrap();
        assert_eq!(
            dreams
                .take_scheduled_day(day.and_hms_opt(3, 0, 59).unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            dreams
                .take_scheduled_day(tomorrow.and_hms_opt(3, 1, 0).unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            dreams
                .take_scheduled_day(tomorrow.and_hms_opt(23, 59, 0).unwrap())
                .unwrap(),
            None
        );
        let next_day = tomorrow.succ_opt().unwrap();
        assert_eq!(
            dreams
                .take_scheduled_day(next_day.and_hms_opt(3, 0, 20).unwrap())
                .unwrap(),
            Some(next_day)
        );
        for invalid in ["3:00", "24:00", "03:60", "03:00:00", "03:00Z", ""] {
            assert!(parse_time(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn checkpoint_survives_restart_and_only_new_input_or_story_work_opens_another_phase() {
        let dir = tempfile::tempdir().unwrap();
        let mut config: Config = toml::from_str(
            r#"
            [[projects]]
            id = "project"
            repo = "."
            appflowy_page = "Stories"
            mode = "master"
            base_branch = "main"
            "#,
        )
        .unwrap();
        config.orchestrator.runtime_dir = dir.path().join("runtime");
        config.projects[0].repo = dir.path().join("repo");
        let project = &config.projects[0];
        let files = project.repo.join("dreams");
        let examples = project.repo.join("examples");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&examples).unwrap();
        let example = examples.join("first.md");
        fs::write(&example, "first").unwrap();
        fs::write(files.join("02.md"), "second").unwrap();
        std::os::unix::fs::symlink("../examples/first.md", files.join("01.md")).unwrap();
        std::os::unix::fs::symlink("../examples/missing.md", files.join("missing.md")).unwrap();
        std::os::unix::fs::symlink("../examples", files.join("directory.md")).unwrap();
        fs::write(files.join("ignored.txt"), "not Markdown").unwrap();

        let day = NaiveDate::from_ymd_opt(2026, 11, 23).unwrap();
        let tomorrow = day.succ_opt().unwrap();
        let later = tomorrow.succ_opt().unwrap();
        let mut dreams = Dreams::new(&config).unwrap();
        let phase = dreams.prepare(project, day).unwrap().unwrap();
        let tasks = dreams.start(&project.id, phase).unwrap();
        assert_eq!(
            tasks
                .iter()
                .map(|task| task.name.as_str())
                .collect::<Vec<_>>(),
            ["01.md", "02.md"]
        );
        assert_eq!(tasks[0].instructions, "first");

        let mut dreams = Dreams::new(&config).unwrap();
        assert!(dreams.prepare(project, day).unwrap().is_none());
        assert!(dreams.prepare(project, tomorrow).unwrap().is_none());
        assert_eq!(
            dreams
                .take_scheduled_day(tomorrow.and_hms_opt(3, 0, 0).unwrap())
                .unwrap(),
            Some(tomorrow)
        );
        dreams.record_story_work(&project.id).unwrap();

        let mut dreams = Dreams::new(&config).unwrap();
        assert_eq!(
            dreams
                .take_scheduled_day(tomorrow.and_hms_opt(13, 0, 0).unwrap())
                .unwrap(),
            None
        );
        let scheduled = dreams
            .take_scheduled_day(later.and_hms_opt(3, 0, 0).unwrap())
            .unwrap()
            .unwrap();
        let phase = dreams.prepare(project, scheduled).unwrap().unwrap();
        dreams.start(&project.id, phase).unwrap();
        let next_day = later.succ_opt().unwrap();
        assert!(dreams.prepare(project, next_day).unwrap().is_none());
        fs::remove_file(files.join("02.md")).unwrap();
        assert!(dreams.prepare(project, next_day).unwrap().is_none());
        fs::write(example, "edited first").unwrap();
        assert!(dreams.prepare(project, later).unwrap().is_none());
        let phase = dreams.prepare(project, next_day).unwrap().unwrap();
        assert_eq!(
            dreams.start(&project.id, phase).unwrap()[0].instructions,
            "edited first"
        );
    }
}
