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
    review::pipeline_api::{Action, Client, Job, Pipeline},
};

mod view;

pub(crate) const BINDINGS: &[(&str, &str)] = &[
    ("4", "Show all pipelines for the current GitLab project"),
    ("Enter / Esc", "Pipelines: open jobs or logs / go back"),
    ("↑↓ / j/k", "Pipelines: move selection or scroll logs"),
    (
        "Tab",
        "Pipelines: switch between jobs, artifacts, and open logs",
    ),
    ("s", "Pipelines: start a manual job"),
    ("r", "Pipelines: restart a finished job"),
    ("x", "Pipelines: cancel a queued or running job"),
    ("v", "Pipelines: add or replace a variable for a manual job"),
    ("d", "Pipelines: download the selected job artifact"),
    ("y", "Pipelines: copy open job logs"),
    ("R", "Pipelines: refresh the pipeline list or open job log"),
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
    List(io::Result<(Client, Vec<Pipeline>)>),
    Jobs(u64, io::Result<Vec<Job>>),
    Trace(u64, io::Result<String>),
    Change(Action, io::Result<(Job, io::Result<Pipeline>)>),
    Download(io::Result<PathBuf>),
}

#[derive(Default)]
pub(crate) struct Pipelines {
    root: Option<PathBuf>,
    client: Option<Client>,
    scope: String,
    list_needed: bool,
    pipelines: Vec<Pipeline>,
    jobs: Vec<Job>,
    pipeline_cursor: usize,
    job_cursor: usize,
    artifact_cursor: usize,
    focus: Focus,
    loaded_pipeline: Option<u64>,
    trace_job: Option<u64>,
    trace: Option<String>,
    trace_error: Option<String>,
    log_scroll: usize,
    log_column: usize,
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
        if self.root.as_deref() != root {
            *self = Self {
                root: root.map(Path::to_path_buf),
                ..Self::default()
            };
            self.list_needed = root.is_some();
        }
        if root.is_none() {
            self.status = "Open a GitLab repository to view its pipelines.".into();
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
        let full = match self.focus {
            Focus::Pipelines => " ↑↓/jk Select pipeline  Enter Jobs  R Refresh  ? Keys ",
            Focus::Jobs => {
                " ↵ Logs  Esc Back  s Start  r Retry  x Cancel  v Vars  d Save  Tab Focus  ? Keys "
            }
            Focus::Artifacts => " ↑↓/jk Select artifact  ↵/d Download  Tab Jobs  Esc Back  ? Keys ",
            Focus::Log => " ↑↓/jk Scroll  ←→ Pan  Esc Back  y Copy  R Refresh  Tab Focus  ? Keys ",
        };
        let short = match self.focus {
            Focus::Pipelines => " ↵ Jobs  R Refresh  ? Keys ",
            Focus::Jobs => " ↵ Logs  s Start  r Retry  x Cancel  v Vars  d Save  ? Keys ",
            Focus::Artifacts => " ↵ Save  Esc Back  ? Keys ",
            Focus::Log => " y Copy  R Refresh  Esc Back  ? Keys ",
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
    }

    fn clear_jobs(&mut self) {
        self.jobs.clear();
        self.job_cursor = 0;
        self.artifact_cursor = 0;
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
                    self.status = "Pipeline request stopped unexpectedly. Press R to retry.".into()
                }
            }
            self.changing = false;
            dirty = true;
        }
        if !active || self.busy() {
            return dirty;
        }
        if self.list_needed
            && let Some(root) = self.root.clone()
        {
            self.list_needed = false;
            self.status = "Loading project pipelines…".into();
            self.pending = Some(thread::spawn(move || {
                Reply::List((|| {
                    let client = Client::connect(&root)?;
                    let pipelines = client.pipelines()?;
                    Ok((client, pipelines))
                })())
            }));
        } else if let (Some(client), Some(id)) = (&self.client, self.selected_pipeline()) {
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
            Reply::List(Ok((client, pipelines))) => {
                let selected = self.selected_pipeline();
                self.pipeline_cursor = pipelines
                    .iter()
                    .position(|pipeline| Some(pipeline.id) == selected)
                    .unwrap_or_else(|| self.pipeline_cursor.min(pipelines.len().saturating_sub(1)));
                self.pipelines = pipelines;
                self.scope = client.scope();
                self.client = Some(client);
                self.status.clear();
            }
            Reply::List(Err(error)) => self.status = format!("Could not load pipelines: {error}"),
            Reply::Jobs(id, result)
                if self.selected_pipeline() == Some(id) && self.loaded_pipeline == Some(id) =>
            {
                match result {
                    Ok(jobs) => self.jobs = jobs,
                    Err(error) => self.job_error = Some(format!("Could not load jobs: {error}")),
                }
            }
            Reply::Trace(id, result) if self.trace_job == Some(id) => match result {
                Ok(trace) => self.trace = Some(trace),
                Err(error) => self.trace_error = Some(format!("Could not load logs: {error}")),
            },
            Reply::Change(action, Ok((job, pipeline))) => {
                if let Some(old) = self.jobs.get_mut(self.job_cursor) {
                    *old = job;
                }
                self.variables.clear();
                self.artifact_cursor = 0;
                if self.focus == Focus::Artifacts
                    && self
                        .selected_job()
                        .is_some_and(|job| job.artifacts.is_empty())
                {
                    self.focus = Focus::Jobs;
                }
                self.clear_trace();
                self.status = format!("{} request accepted.", action_label(action));
                match pipeline {
                    Ok(pipeline) => {
                        if let Some(old) = self.pipelines.get_mut(self.pipeline_cursor) {
                            *old = pipeline;
                        }
                    }
                    Err(error) => self
                        .status
                        .push_str(&format!(" Pipeline status could not refresh: {error}")),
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
            Reply::Jobs(..) | Reply::Trace(..) => (),
        }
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
            KeyCode::Home if self.focus == Focus::Log => self.log_scroll = 0,
            KeyCode::End if self.focus == Focus::Log => self.log_scroll = usize::MAX,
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
                let has_artifact = self
                    .selected_job()
                    .is_some_and(|job| !job.artifacts.is_empty());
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
                    self.list_needed = true;
                } else {
                    self.open(None);
                }
            }
            KeyCode::Char('s') => self.confirm(Action::Start),
            KeyCode::Char('r') => self.confirm(Action::Restart),
            KeyCode::Char('x') => self.confirm(Action::Cancel),
            KeyCode::Char('v') => {
                if self.focus != Focus::Pipelines {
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
        match self.focus {
            Focus::Pipelines => {
                let next = step(self.pipeline_cursor).min(self.pipelines.len().saturating_sub(1));
                if next != self.pipeline_cursor {
                    self.pipeline_cursor = next;
                    self.status.clear();
                    self.clear_jobs();
                }
            }
            Focus::Jobs => {
                let next = step(self.job_cursor).min(self.jobs.len().saturating_sub(1));
                if next != self.job_cursor {
                    self.job_cursor = next;
                    self.artifact_cursor = 0;
                    self.status.clear();
                    self.variables.clear();
                    self.clear_trace();
                }
            }
            Focus::Log => self.log_scroll = step(self.log_scroll),
            Focus::Artifacts => {
                if let Some(job) = self.selected_job() {
                    self.artifact_cursor =
                        step(self.artifact_cursor).min(job.artifacts.len().saturating_sub(1));
                }
            }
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
        if self.focus == Focus::Pipelines || self.busy() {
            return;
        }
        let Some(job) = self.selected_job() else {
            return;
        };
        let status = job.status.as_str();
        let allowed = match action {
            Action::Start => status == "manual",
            Action::Restart => matches!(status, "success" | "failed" | "canceled"),
            Action::Cancel => matches!(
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
            self.status = if matches!(action, Action::Start) && status == "pending" {
                "This job is already queued for a GitLab runner.".into()
            } else {
                format!(
                    "Cannot {} a {status} job.",
                    action_label(action).to_ascii_lowercase()
                )
            };
        }
    }

    fn change(&mut self, action: Action) {
        let (Some(client), Some(pipeline), Some(job)) =
            (&self.client, self.selected_pipeline(), self.selected_job())
        else {
            return;
        };
        let id = job.id;
        let client = client.clone();
        let variables = if matches!(action, Action::Start) {
            self.variables.clone().into_iter().collect()
        } else {
            Vec::new()
        };
        self.changing = true;
        self.status = format!("{} job #{id}…", action_label(action));
        self.pending = Some(thread::spawn(move || {
            Reply::Change(
                action,
                client
                    .change(id, action, variables)
                    .map(|job| (job, client.pipeline(pipeline))),
            )
        }));
    }

    fn download(&mut self) {
        if self.focus == Focus::Pipelines || self.busy() {
            return;
        }
        let (Some(client), Some(root), Some(job)) = (&self.client, &self.root, self.selected_job())
        else {
            return;
        };
        let Some(artifact) = job.artifacts.get(self.artifact_cursor).cloned() else {
            self.status = "This job has no downloadable artifacts.".into();
            return;
        };
        let (client, root, id) = (client.clone(), root.clone(), job.id);
        self.status = format!("Downloading artifacts for job #{id}…");
        self.changing = true;
        self.pending = Some(thread::spawn(move || {
            Reply::Download(client.download(id, &artifact, &root))
        }));
    }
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
    fn pipeline_job_navigation_never_reuses_another_jobs_logs_or_variables() {
        let mut tab = Pipelines {
            pipelines: vec![Pipeline {
                id: 9,
                status: "running".into(),
                reference: "main".into(),
            }],
            jobs: vec![
                Job {
                    id: 7,
                    name: "deploy".into(),
                    status: "manual".into(),
                    artifacts: vec![crate::review::pipeline_api::Artifact {
                        filename: "build.zip".into(),
                        kind: "archive",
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
