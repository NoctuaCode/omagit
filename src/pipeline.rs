use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Alignment,
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    desktop::{self, Palette},
    review::{
        Project,
        pipeline_api::{Action, Artifact, Client, Job, Kind, Pipeline},
    },
    ui::panel_search::PanelMatches,
};

mod view;

pub(crate) const BINDINGS: &[(&str, &str)] = &[
    (
        "4",
        "Show GitLab Pipelines or GitHub Actions for the current repository",
    ),
    (
        "Enter / Esc",
        "Pipelines / Actions: open jobs or logs / go back",
    ),
    (
        "↑↓ / j/k",
        "Pipelines / Actions: move selection or scroll logs",
    ),
    (
        "Tab",
        "Pipelines / Actions: switch between jobs, artifacts, and logs",
    ),
    ("s", "GitLab: start a manual job"),
    ("r", "Pipelines / Actions: rerun a finished job"),
    ("x", "Cancel a GitLab job or a GitHub workflow run"),
    ("v", "GitLab: add or replace a variable for a manual job"),
    (
        "d",
        "Download the selected job artifact (GitLab) or run artifact (GitHub)",
    ),
    ("y", "Pipelines / Actions: copy open job logs"),
    ("R", "Pipelines / Actions: refresh the list or open job log"),
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Focus {
    #[default]
    Pipelines,
    Jobs,
    Artifacts,
    Log,
}

enum Modal {
    Variables { input: String },
    Confirm { action: Action },
}

enum Reply {
    Discover(io::Result<Client>),
    List(io::Result<(Client, Vec<Pipeline>)>),
    Jobs(u64, io::Result<Vec<Job>>),
    Artifacts(u64, io::Result<Vec<Artifact>>),
    Trace(u64, io::Result<String>),
    Change(Action, io::Result<(Option<Job>, io::Result<Pipeline>)>),
    Download(io::Result<PathBuf>),
}

#[derive(Default)]
pub(crate) struct Pipelines {
    root: Option<PathBuf>,
    remote: Option<Client>,
    client: Option<Client>,
    discovered: Option<Client>,
    discover_needed: bool,
    kind: Kind,
    scope: String,
    pipelines: Vec<Pipeline>,
    jobs: Vec<Job>,
    pipeline_cursor: usize,
    job_cursor: usize,
    artifact_cursor: usize,
    run_artifacts: Vec<Artifact>,
    run_artifacts_loaded: bool,
    artifact_error: Option<String>,
    focus: Focus,
    loaded_pipeline: Option<u64>,
    trace_job: Option<u64>,
    trace: Option<String>,
    trace_error: Option<String>,
    log_scroll: usize,
    log_column: usize,
    log_match: Option<usize>,
    status: String,
    job_error: Option<String>,
    pending: Option<JoinHandle<Reply>>,
    changing: bool,
    modal: Option<Modal>,
    confirm_shown: bool,
    variables: BTreeMap<String, String>,
}

impl Pipelines {
    pub(crate) fn open(&mut self, root: Option<&Path>) {
        if self.root.as_deref() != root || self.remote.is_some() {
            *self = Self {
                root: root.map(Path::to_path_buf),
                ..Self::default()
            };
            self.discover_needed = root.is_some();
        }
        if root.is_none() {
            self.status = "Open a hosted repository to view its CI runs.".into();
        }
    }

    pub(crate) fn open_remote(&mut self, project: &Project, directory: &Path) -> io::Result<()> {
        let client = Client::for_project(project.clone())?;
        *self = Self {
            root: Some(directory.into()),
            kind: client.kind(),
            scope: client.scope(),
            discovered: Some(client.clone()),
            remote: Some(client),
            ..Self::default()
        };
        Ok(())
    }

    pub(crate) fn tab_title(&self) -> &'static str {
        match self.kind {
            Kind::Gitlab => " 4 Pipelines ",
            Kind::Github => " 4 Actions ",
        }
    }

    pub(crate) fn supports_gitlab_tabs(&self) -> bool {
        // Don't show GitLab-only tabs while identifying a local checkout's forge.
        !self.discover_needed && self.kind == Kind::Gitlab
    }

    pub(crate) fn run_count(&self) -> Option<usize> {
        self.client.as_ref().map(|_| self.pipelines.len())
    }

    fn runs_label(&self) -> &'static str {
        match self.kind {
            Kind::Gitlab => "pipelines",
            Kind::Github => "workflow runs",
        }
    }

    fn cancel_is_run(&self, action: Action) -> bool {
        self.kind == Kind::Github && matches!(action, Action::Cancel)
    }

    fn artifacts(&self) -> &[Artifact] {
        if self.kind == Kind::Github {
            &self.run_artifacts
        } else {
            self.selected_job()
                .map_or(&[], |job| job.artifacts.as_slice())
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn applying(&self) -> bool {
        self.changing
    }

    pub(crate) fn modal(&self) -> bool {
        self.modal.is_some()
    }

    pub(crate) fn bindings(&self, width: u16, palette: Palette) -> Line<'static> {
        let (full, short) = match (self.kind, self.focus) {
            (Kind::Github, Focus::Pipelines) => (
                " ↑↓/jk Select run  Enter Jobs  x Cancel run  R Refresh  ? Keys ",
                " ↵ Jobs  x Cancel run  R Refresh  ? Keys ",
            ),
            (Kind::Github, Focus::Jobs) => (
                " ↵ Logs  Esc Back  r Rerun job  x Cancel run  d Save  Tab Focus  ? Keys ",
                " ↵ Logs  r Rerun job  x Cancel run  ? Keys ",
            ),
            (Kind::Gitlab, Focus::Pipelines) => (
                " ↑↓/jk Select pipeline  Enter Jobs  R Refresh  ? Keys ",
                " ↵ Jobs  R Refresh  ? Keys ",
            ),
            (Kind::Gitlab, Focus::Jobs) => (
                " ↵ Logs  Esc Back  s Start  r Retry  x Cancel  v Vars  d Save  Tab Focus  ? Keys ",
                " ↵ Logs  s Start  r Retry  x Cancel  v Vars  d Save  ? Keys ",
            ),
            (_, Focus::Artifacts) => (
                " ↑↓/jk Select artifact  ↵/d Download  Tab Jobs  Esc Back  ? Keys ",
                " ↵ Save  Esc Back  ? Keys ",
            ),
            (_, Focus::Log) => (
                " ↑↓/jk Scroll  ←→ Pan  Esc Back  y Copy  R Refresh  Tab Focus  ? Keys ",
                " y Copy  R Refresh  Esc Back  ? Keys ",
            ),
        };
        let hint = [full, short, " ? Keys "]
            .into_iter()
            .find(|hint| hint.width() <= usize::from(width))
            .unwrap_or("");
        Line::from(Span::styled(hint, Style::default().fg(palette.foreground)))
            .alignment(Alignment::Center)
    }

    fn selected_pipeline(&self) -> Option<u64> {
        self.pipelines
            .get(self.pipeline_cursor)
            .map(|pipeline| pipeline.id)
    }

    fn selected_job(&self) -> Option<&Job> {
        self.jobs.get(self.job_cursor)
    }

    fn clear_trace(&mut self) {
        self.trace_job = None;
        self.trace = None;
        self.trace_error = None;
        self.log_scroll = 0;
        self.log_column = 0;
        self.log_match = None;
    }

    fn clear_jobs(&mut self) {
        self.jobs.clear();
        self.job_cursor = 0;
        self.artifact_cursor = 0;
        self.run_artifacts.clear();
        self.run_artifacts_loaded = false;
        self.artifact_error = None;
        self.loaded_pipeline = None;
        self.job_error = None;
        self.variables.clear();
        self.clear_trace();
    }

    pub(crate) fn tick(&mut self, active: bool) -> bool {
        let mut dirty = false;
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = self.pending.take().expect("finished pipeline request");
            match task.join() {
                Ok(reply) => self.finish(reply),
                Err(_) => {
                    self.discover_needed = false;
                    self.status = "Pipeline request stopped unexpectedly. Press R to retry.".into()
                }
            }
            self.changing = false;
            dirty = true;
        }
        if self.busy() {
            return dirty;
        }
        if self.discover_needed
            && let Some(root) = self.root.clone()
        {
            self.pending = Some(thread::spawn(move || {
                Reply::Discover(Client::discover(&root))
            }));
            return true;
        }
        if self.modal.is_some() {
            return dirty;
        }
        if (active || self.remote.is_some())
            && let Some(project) = self.discovered.take()
        {
            self.status = format!("Loading {}…", self.runs_label());
            self.pending = Some(thread::spawn(move || {
                Reply::List((|| {
                    let client = project.authenticate()?;
                    let pipelines = client.pipelines()?;
                    Ok((client, pipelines))
                })())
            }));
        } else if active && let (Some(client), Some(id)) = (&self.client, self.selected_pipeline())
        {
            if self.loaded_pipeline != Some(id) {
                self.loaded_pipeline = Some(id);
                let client = client.clone();
                self.pending = Some(thread::spawn(move || Reply::Jobs(id, client.jobs(id))));
            } else if self.focus == Focus::Log
                && let Some(id) = self.selected_job().map(|job| job.id)
                && self.trace_job != Some(id)
            {
                self.trace_job = Some(id);
                let client = client.clone();
                self.pending = Some(thread::spawn(move || {
                    Reply::Trace(id, client.log(id).map(clean_trace))
                }));
            } else if self.kind == Kind::Github
                && self.focus != Focus::Pipelines
                && !self.run_artifacts_loaded
            {
                let client = client.clone();
                self.pending = Some(thread::spawn(move || {
                    Reply::Artifacts(id, client.run_artifacts(id))
                }));
            } else {
                return dirty;
            }
        } else {
            return dirty;
        }
        true
    }

    fn finish(&mut self, reply: Reply) {
        match reply {
            Reply::Discover(Ok(project)) => {
                self.discover_needed = false;
                let scope = project.scope();
                let kind = project.kind();
                if self.scope != scope || self.kind != kind {
                    self.client = None;
                    self.pipelines.clear();
                    self.pipeline_cursor = 0;
                    self.clear_jobs();
                }
                self.scope = scope;
                self.kind = kind;
                self.discovered = Some(project);
            }
            Reply::Discover(Err(error)) => {
                self.discover_needed = false;
                self.discovered = None;
                self.client = None;
                self.pipelines.clear();
                self.scope.clear();
                self.kind = Kind::default();
                self.status = format!("Could not identify a hosted repository: {error}");
            }
            Reply::List(Ok((client, pipelines))) => {
                let selected = self.selected_pipeline();
                self.pipeline_cursor = pipelines
                    .iter()
                    .position(|pipeline| Some(pipeline.id) == selected)
                    .unwrap_or_else(|| self.pipeline_cursor.min(pipelines.len().saturating_sub(1)));
                self.pipelines = pipelines;
                self.client = Some(client);
                self.status.clear();
            }
            Reply::List(Err(error)) => {
                self.pipelines.clear();
                self.client = None;
                self.status = format!("Could not load {}: {error}", self.runs_label());
            }
            Reply::Jobs(id, result)
                if self.selected_pipeline() == Some(id) && self.loaded_pipeline == Some(id) =>
            {
                match result {
                    Ok(jobs) => self.jobs = jobs,
                    Err(error) => self.job_error = Some(format!("Could not load jobs: {error}")),
                }
            }
            Reply::Artifacts(id, result)
                if self.selected_pipeline() == Some(id) && self.loaded_pipeline == Some(id) =>
            {
                self.run_artifacts_loaded = true;
                match result {
                    Ok(artifacts) => self.run_artifacts = artifacts,
                    Err(error) => {
                        self.artifact_error = Some(format!("Could not load run artifacts: {error}"))
                    }
                }
            }
            Reply::Trace(id, result) if self.trace_job == Some(id) => match result {
                Ok(trace) => self.trace = Some(trace),
                Err(error) => self.trace_error = Some(format!("Could not load logs: {error}")),
            },
            Reply::Change(action, Ok((job, pipeline))) => {
                if let Some(job) = job {
                    self.jobs[self.job_cursor] = job;
                    self.variables.clear();
                    self.artifact_cursor = 0;
                    if self.focus == Focus::Artifacts && self.artifacts().is_empty() {
                        self.focus = Focus::Jobs;
                    }
                    self.clear_trace();
                } else {
                    self.clear_jobs();
                    if self.focus != Focus::Pipelines {
                        self.focus = Focus::Jobs;
                    }
                }
                self.status = format!("{} request accepted.", action_label(action));
                match pipeline {
                    Ok(pipeline) => {
                        if let Some(old) = self.pipelines.get_mut(self.pipeline_cursor) {
                            *old = pipeline;
                        }
                    }
                    Err(error) => self
                        .status
                        .push_str(&format!(" CI status could not refresh: {error}")),
                }
            }
            Reply::Change(action, Err(error)) => {
                self.status = format!("{} failed: {error}", action_label(action))
            }
            Reply::Download(Ok(path)) => {
                self.status = format!("Downloaded {}", crate::workspace::path_label(&path))
            }
            Reply::Download(Err(error)) => {
                self.status = format!("Artifact download failed: {error}")
            }
            Reply::Jobs(..) | Reply::Artifacts(..) | Reply::Trace(..) => (),
        }
    }

    pub(crate) fn editing_text(&self) -> bool {
        matches!(self.modal, Some(Modal::Variables { .. }))
    }

    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(Modal::Variables { input }) = &mut self.modal {
            input.extend(text.chars().filter(|ch| !ch.is_control()));
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) {
        if let Some(modal) = self.modal.take() {
            if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
                self.modal_key(modal, key);
            } else {
                self.modal = Some(modal);
            }
            return;
        }
        if self.changing || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(false, 1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(true, 1),
            KeyCode::PageUp => self.move_cursor(false, 10),
            KeyCode::PageDown => self.move_cursor(true, 10),
            KeyCode::Left if self.focus == Focus::Log => {
                self.log_column = self.log_column.saturating_sub(8)
            }
            KeyCode::Right if self.focus == Focus::Log => {
                self.log_column = self.log_column.saturating_add(8)
            }
            KeyCode::Home if self.focus == Focus::Log => {
                self.log_scroll = 0;
                self.log_match = None;
            }
            KeyCode::End if self.focus == Focus::Log => {
                self.log_scroll = usize::MAX;
                self.log_match = None;
            }
            KeyCode::Esc => match self.focus {
                Focus::Pipelines => (),
                Focus::Jobs => {
                    self.focus = Focus::Pipelines;
                    self.variables.clear();
                }
                Focus::Artifacts | Focus::Log => {
                    self.focus = Focus::Jobs;
                    self.clear_trace();
                }
            },
            KeyCode::Tab | KeyCode::BackTab => {
                let has_artifact = !self.artifacts().is_empty();
                let has_log = self.trace_job.is_some();
                let backwards = key.code == KeyCode::BackTab;
                self.focus = match (self.focus, backwards) {
                    (Focus::Pipelines, _) => Focus::Pipelines,
                    (Focus::Jobs, false) if has_log => Focus::Log,
                    (Focus::Jobs, _) if has_artifact => Focus::Artifacts,
                    (Focus::Jobs, _) if has_log => Focus::Log,
                    (Focus::Log, false) if has_artifact => Focus::Artifacts,
                    (Focus::Artifacts, true) if has_log => Focus::Log,
                    _ => Focus::Jobs,
                };
            }
            _ if key.kind != KeyEventKind::Press => (),
            KeyCode::Enter => match self.focus {
                Focus::Pipelines if self.selected_pipeline().is_some() => self.focus = Focus::Jobs,
                Focus::Jobs if self.selected_job().is_some() => self.focus = Focus::Log,
                Focus::Artifacts => self.download(),
                _ => (),
            },
            KeyCode::Char('R') => {
                self.status.clear();
                if self.focus == Focus::Log {
                    self.clear_trace();
                } else if self.root.is_some() {
                    self.focus = Focus::Pipelines;
                    self.clear_jobs();
                    if let Some(remote) = &self.remote {
                        self.discovered = Some(remote.clone());
                    } else {
                        self.discover_needed = true;
                    }
                } else {
                    self.open(None);
                }
            }
            KeyCode::Char('s') => self.confirm(Action::Start),
            KeyCode::Char('r') => self.confirm(Action::Restart),
            KeyCode::Char('x') => self.confirm(Action::Cancel),
            KeyCode::Char('v') => {
                if self.kind == Kind::Github {
                    self.status = "GitHub does not accept variables for individual jobs.".into();
                } else if self.focus != Focus::Pipelines {
                    match self.selected_job() {
                        Some(job) if job.status == "manual" => {
                            self.modal = Some(Modal::Variables {
                                input: String::new(),
                            })
                        }
                        Some(_) => {
                            self.status =
                                "GitLab accepts custom variables only when starting a manual job."
                                    .into()
                        }
                        None => (),
                    }
                }
            }
            KeyCode::Char('d') => self.download(),
            KeyCode::Char('y') if self.focus != Focus::Pipelines => {
                self.status = match &self.trace {
                    Some(trace) if !trace.is_empty() => match desktop::copy_text(trace) {
                        Ok(()) => "Copied job logs.".into(),
                        Err(error) => format!("Could not copy logs: {error}"),
                    },
                    _ => "Open a job with logs before copying them.".into(),
                };
            }
            _ => (),
        }
    }

    fn move_cursor(&mut self, down: bool, amount: usize) {
        let step = |index: usize| {
            if down {
                index.saturating_add(amount)
            } else {
                index.saturating_sub(amount)
            }
        };
        let index = match self.focus {
            Focus::Pipelines => {
                step(self.pipeline_cursor).min(self.pipelines.len().saturating_sub(1))
            }
            Focus::Jobs => step(self.job_cursor).min(self.jobs.len().saturating_sub(1)),
            Focus::Artifacts => {
                step(self.artifact_cursor).min(self.artifacts().len().saturating_sub(1))
            }
            Focus::Log => {
                self.log_match = None;
                self.log_scroll = step(self.log_scroll);
                return;
            }
        };
        self.jump_to_match(index);
    }

    pub(crate) fn panel_matches<'a>(&'a self, matches: &mut PanelMatches<'a>) -> &'static str {
        match self.focus {
            Focus::Pipelines => {
                for (index, run) in self.pipelines.iter().enumerate() {
                    let name = run.name.as_deref();
                    let (suffix, reference) = if name.is_some() {
                        (" · ", run.reference.as_str())
                    } else {
                        ("", "")
                    };
                    matches.add(
                        index,
                        format!(
                            "{} · #{} · {}{suffix}{reference}",
                            name.unwrap_or(&run.reference),
                            run.id,
                            run.status,
                        ),
                    );
                }
                if self.kind == Kind::Github {
                    "Workflow runs"
                } else {
                    "Pipelines"
                }
            }
            Focus::Jobs => {
                for (index, job) in self.jobs.iter().enumerate() {
                    matches.add(index, format!("{} · {}", job.name, job.status));
                }
                "Jobs"
            }
            Focus::Artifacts => {
                for (index, artifact) in self.artifacts().iter().enumerate() {
                    matches.add(index, artifact.filename.as_str());
                }
                "Artifacts"
            }
            Focus::Log => {
                if let Some(trace) = &self.trace {
                    for (index, line) in trace.lines().enumerate() {
                        matches.add(index, line);
                    }
                }
                "Job log"
            }
        }
    }

    pub(crate) fn jump_to_match(&mut self, index: usize) {
        match self.focus {
            Focus::Pipelines if index != self.pipeline_cursor => {
                self.pipeline_cursor = index;
                self.status.clear();
                self.clear_jobs();
            }
            Focus::Jobs if index != self.job_cursor => {
                self.job_cursor = index;
                self.artifact_cursor = 0;
                self.status.clear();
                self.variables.clear();
                self.clear_trace();
            }
            Focus::Artifacts => self.artifact_cursor = index,
            Focus::Log => {
                self.log_scroll = index;
                self.log_match = Some(index);
            }
            _ => (),
        }
    }

    fn modal_key(&mut self, mut modal: Modal, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            return;
        }
        match (&mut modal, key.code) {
            (Modal::Variables { input }, KeyCode::Enter) if key.kind == KeyEventKind::Press => {
                if let Some((name, value)) = variable(input) {
                    self.variables.insert(name.to_owned(), value.to_owned());
                    self.status = format!(
                        "{} variable(s) staged for this job. v Add more · s Start",
                        self.variables.len()
                    );
                    return;
                }
                self.status = "Use KEY=value: letters, digits or underscores, starting with a letter or underscore.".into();
            }
            (Modal::Variables { input }, KeyCode::Backspace) => {
                input.pop();
            }
            (Modal::Variables { input }, KeyCode::Char(ch)) if !ch.is_control() => input.push(ch),
            (Modal::Confirm { action }, KeyCode::Enter)
                if key.kind == KeyEventKind::Press && self.confirm_shown =>
            {
                self.change(*action);
                return;
            }
            _ => (),
        }
        self.modal = Some(modal);
    }

    fn confirm(&mut self, action: Action) {
        let run_action = self.cancel_is_run(action);
        if self.busy()
            || self.discover_needed
            || self.discovered.is_some()
            || self.focus == Focus::Pipelines && !run_action
        {
            return;
        }
        let Some(run) = self.pipelines.get(self.pipeline_cursor) else {
            return;
        };
        let status = if run_action {
            run.status.as_str()
        } else if let Some(job) = self.selected_job() {
            job.status.as_str()
        } else {
            return;
        };
        let allowed = match (self.kind, action) {
            (Kind::Github, Action::Start) => {
                self.status = "GitHub starts jobs through workflow runs, not individually.".into();
                return;
            }
            (Kind::Github, Action::Cancel) => github_active(status),
            (Kind::Github, Action::Restart) => {
                github_finished(status) && github_finished(&run.status)
            }
            (Kind::Gitlab, Action::Start) => status == "manual",
            (Kind::Gitlab, Action::Restart) => matches!(status, "success" | "failed" | "canceled"),
            (Kind::Gitlab, Action::Cancel) => matches!(
                status,
                "created"
                    | "scheduled"
                    | "pending"
                    | "preparing"
                    | "running"
                    | "waiting_for_resource"
            ),
        };
        if allowed {
            self.status.clear();
            self.confirm_shown = false;
            self.modal = Some(Modal::Confirm { action });
        } else {
            self.status = match (self.kind, action) {
                (Kind::Github, Action::Restart) => {
                    "Wait for the workflow run to finish before rerunning a job.".into()
                }
                (Kind::Gitlab, Action::Start) if status == "pending" => {
                    "This job is already queued for a GitLab runner.".into()
                }
                _ => format!(
                    "Cannot {} a {status} {}.",
                    action_label(action).to_ascii_lowercase(),
                    if run_action { "workflow run" } else { "job" }
                ),
            };
        }
    }

    fn change(&mut self, action: Action) {
        let (Some(client), Some(pipeline)) = (&self.client, self.selected_pipeline()) else {
            return;
        };
        let (job, target, id) = if self.cancel_is_run(action) {
            (None, "workflow run", pipeline)
        } else if let Some(job) = self.selected_job() {
            (Some(job.id), "job", job.id)
        } else {
            return;
        };
        let client = client.clone();
        let variables = if matches!(action, Action::Start) {
            self.variables.clone().into_iter().collect()
        } else {
            Vec::new()
        };
        self.changing = true;
        self.status = format!("{} {target} #{id}…", action_label(action));
        self.pending = Some(thread::spawn(move || {
            Reply::Change(
                action,
                client
                    .change(pipeline, job, action, variables)
                    .map(|job| (job, client.pipeline(pipeline))),
            )
        }));
    }

    fn download(&mut self) {
        if self.focus == Focus::Pipelines || self.busy() {
            return;
        }
        let (Some(client), Some(root)) = (&self.client, &self.root) else {
            return;
        };
        let Some(artifact) = self.artifacts().get(self.artifact_cursor).cloned() else {
            self.status = if self.kind == Kind::Github {
                "No downloadable workflow run artifacts."
            } else {
                "This job has no downloadable artifacts."
            }
            .into();
            return;
        };
        let id = match self.kind {
            Kind::Github => self.selected_pipeline(),
            Kind::Gitlab => self.selected_job().map(|job| job.id),
        };
        let Some(id) = id else {
            return;
        };
        let (client, root) = (client.clone(), root.clone());
        self.status = format!(
            "Downloading {}…",
            crate::preview::safe_text(artifact.filename.as_bytes())
        );
        self.changing = true;
        self.pending = Some(thread::spawn(move || {
            Reply::Download(client.download(id, &artifact, &root))
        }));
    }
}

fn github_active(status: &str) -> bool {
    matches!(
        status,
        "queued" | "in_progress" | "pending" | "waiting" | "requested"
    )
}

fn github_finished(status: &str) -> bool {
    matches!(
        status,
        "completed"
            | "success"
            | "failure"
            | "cancelled"
            | "timed_out"
            | "skipped"
            | "neutral"
            | "stale"
            | "startup_failure"
            | "action_required"
    )
}

fn action_label(action: Action) -> &'static str {
    match action {
        Action::Start => "Start",
        Action::Restart => "Restart",
        Action::Cancel => "Cancel",
    }
}

fn variable(input: &str) -> Option<(&str, &str)> {
    let (name, value) = input.split_once('=')?;
    let name = name.trim();
    let mut bytes = name.bytes();
    let head = bytes.next()?;
    ((head.is_ascii_alphabetic() || head == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some((name, value))
}

fn clean_trace(text: String) -> String {
    if !text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        return text;
    }
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(ch) = chars.next_if(|ch| (' '..='~').contains(ch)) {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(ch) = chars.next_if(|ch| *ch != '\n') {
                        if ch == '\x07' || ch == '\x1b' && chars.next_if_eq(&'\\').is_some() {
                            break;
                        }
                    }
                }
                _ => {
                    chars.next_if(|ch| (' '..='~').contains(ch));
                }
            },
            '\n' | '\t' => clean.push(ch),
            '\r' if chars.peek().is_some_and(|&ch| ch != '\n') => clean.push('\n'),
            ch if !ch.is_control() => clean.push(ch),
            _ => (),
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_search_targets_only_the_focused_ci_panel() {
        let run = |id, name: &str| Pipeline {
            id,
            name: Some(name.into()),
            reference: "main".into(),
            status: "success".into(),
        };
        let job = |id, name: &str| Job {
            id,
            name: name.into(),
            status: "success".into(),
            artifacts: Vec::new(),
        };
        let artifact = |name: &str| Artifact {
            filename: name.into(),
            kind: "archive",
            github_id: Some(7),
        };
        let mut tab = Pipelines {
            kind: Kind::Github,
            pipelines: vec![run(1, "Build"), run(2, "Release package")],
            ..Pipelines::default()
        };
        let target = |tab: &Pipelines, query| {
            let mut matches = PanelMatches::new(query);
            tab.panel_matches(&mut matches);
            matches.target(0)
        };
        tab.jump_to_match(target(&tab, "rls pkg").unwrap());
        assert!(tab.focus == Focus::Pipelines && tab.selected_pipeline() == Some(2));

        tab.focus = Focus::Jobs;
        tab.jobs = vec![job(1, "Lint"), job(2, "Publish package")];
        tab.trace = Some("stale trace".into());
        assert_eq!(target(&tab, "rls pkg"), None);
        tab.jump_to_match(target(&tab, "pbl pkg").unwrap());
        assert!(tab.focus == Focus::Jobs && tab.selected_job().unwrap().id == 2);
        assert!(tab.trace.is_none());

        tab.focus = Focus::Artifacts;
        tab.run_artifacts = vec![artifact("notes.txt"), artifact("release.tar")];
        tab.jump_to_match(target(&tab, "rls.tar").unwrap());
        assert!(tab.focus == Focus::Artifacts && tab.artifact_cursor == 1);
        assert!(!tab.busy() && !tab.modal());

        tab.focus = Focus::Log;
        tab.trace = Some("Starting job\nPublishing archive\nFinished successfully".into());
        tab.jump_to_match(target(&tab, "pbsh arch").unwrap());
        assert!(tab.focus == Focus::Log && tab.log_scroll == 1 && tab.log_match == Some(1));
    }

    #[test]
    fn pipeline_job_navigation_never_reuses_another_jobs_logs_or_variables() {
        let mut tab = Pipelines {
            pipelines: vec![Pipeline {
                id: 9,
                name: None,
                status: "running".into(),
                reference: "main".into(),
            }],
            jobs: vec![
                Job {
                    id: 7,
                    name: "deploy".into(),
                    status: "manual".into(),
                    artifacts: vec![Artifact {
                        filename: "build.zip".into(),
                        kind: "archive",
                        github_id: None,
                    }],
                },
                Job {
                    id: 8,
                    name: "test".into(),
                    status: "pending".into(),
                    artifacts: Vec::new(),
                },
            ],
            ..Pipelines::default()
        };
        let key = |tab: &mut Pipelines, code| tab.key(KeyEvent::new(code, KeyModifiers::NONE));
        key(&mut tab, KeyCode::Enter);
        key(&mut tab, KeyCode::Char('v'));
        tab.paste("CONFIG=one=two");
        key(&mut tab, KeyCode::Enter);
        assert_eq!(tab.variables["CONFIG"], "one=two");
        key(&mut tab, KeyCode::Tab);
        assert!(tab.focus == Focus::Artifacts);
        key(&mut tab, KeyCode::Esc);
        key(&mut tab, KeyCode::Enter);
        tab.trace_job = Some(7);
        tab.finish(Reply::Trace(7, Ok("deploy log".into())));
        assert_eq!(tab.trace.as_deref(), Some("deploy log"));
        key(&mut tab, KeyCode::Tab);
        key(&mut tab, KeyCode::Tab);
        key(&mut tab, KeyCode::Tab);
        assert!(tab.focus == Focus::Log);
        key(&mut tab, KeyCode::BackTab);
        key(&mut tab, KeyCode::Down);
        tab.finish(Reply::Trace(7, Ok("late deploy log".into())));
        assert!(tab.trace.is_none());
        assert!(tab.variables.is_empty());
        key(&mut tab, KeyCode::Char('s'));
        assert!(tab.status.contains("already queued"));
        assert!(!tab.modal());
    }

    #[test]
    fn actions_cancel_targets_the_run_and_rerun_waits_for_its_completion() {
        let mut tab = Pipelines {
            kind: Kind::Github,
            pipelines: vec![Pipeline {
                id: 42,
                name: Some("Build".into()),
                reference: "main".into(),
                status: "in_progress".into(),
            }],
            jobs: vec![Job {
                id: 17,
                name: "tests".into(),
                status: "failure".into(),
                artifacts: Vec::new(),
            }],
            ..Pipelines::default()
        };
        let key = |tab: &mut Pipelines, code| tab.key(KeyEvent::new(code, KeyModifiers::NONE));
        key(&mut tab, KeyCode::Char('x'));
        assert!(
            matches!(&tab.modal, Some(Modal::Confirm { action }) if tab.cancel_is_run(*action))
        );
        key(&mut tab, KeyCode::Esc);
        key(&mut tab, KeyCode::Enter);
        key(&mut tab, KeyCode::Char('r'));
        assert!(tab.modal.is_none() && tab.status.contains("workflow run to finish"));
        tab.pipelines[0].status = "failure".into();
        key(&mut tab, KeyCode::Char('r'));
        assert!(matches!(
            tab.modal,
            Some(Modal::Confirm {
                action: Action::Restart
            })
        ));
        key(&mut tab, KeyCode::Esc);
        key(&mut tab, KeyCode::Char('v'));
        assert!(tab.modal.is_none());
    }

    #[test]
    fn pipeline_variables_preserve_values_and_reject_invalid_keys() {
        assert_eq!(variable(" _TARGET= a=b "), Some(("_TARGET", " a=b ")));
        assert_eq!(variable("FLAG="), Some(("FLAG", "")));
        for invalid in ["NAME", "=value", "2NAME=value", "BAD-KEY=value"] {
            assert_eq!(variable(invalid), None);
        }
    }

    #[test]
    fn pipeline_trace_strips_terminal_sequences_without_losing_log_text() {
        let trace = "\x1b[32mbuild\x1b[0m\r\n\x1b]0;TITLE\x07output\t1\rstep\n\x1b]8;;https://example.test\x1b\\label\x1b]8;;\x1b\\";
        assert_eq!(clean_trace(trace.into()), "build\noutput\t1\nstep\nlabel");
    }
}
