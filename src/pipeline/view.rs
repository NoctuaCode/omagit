use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Borders, Clear, Paragraph, Wrap},
};

use super::{Focus, Kind, Modal, Pipelines, action_label};
use crate::{
    config::Settings,
    desktop::{Palette, mix},
    preview::safe_text,
};

#[derive(Clone, Copy)]
struct Colors {
    base: Style,
    palette: Palette,
}

impl Colors {
    fn muted(self) -> Style {
        self.base.fg(self.palette.muted)
    }

    fn active(self) -> Style {
        Style::default()
            .fg(self.palette.accent)
            .add_modifier(Modifier::BOLD)
    }

    fn row(self, selected: bool) -> Style {
        if selected {
            self.base
                .bg(mix(
                    self.base.bg.unwrap_or(Color::Reset),
                    self.palette.accent,
                    32,
                ))
                .add_modifier(Modifier::BOLD)
        } else {
            self.base
        }
    }
}

impl Pipelines {
    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        mut left: Rect,
        mut right: Rect,
        settings: Settings,
        palette: Palette,
    ) {
        let colors = Colors {
            base: Style::default()
                .fg(palette.foreground)
                .bg(palette.surface(settings.transparent)),
            palette,
        };
        let busy = self.busy();
        let github = self.kind == Kind::Github;
        let pipeline = self.pipelines.get(self.pipeline_cursor);
        let in_pipelines = self.focus == Focus::Pipelines;
        let status = if self.status.is_empty() && busy {
            "Working…"
        } else {
            &self.status
        };
        // When the list couldn't load, give its status the space of the empty list.
        if !self.pipelines.is_empty() && !status.is_empty() && left.height > 4 && right.height > 4 {
            left.height -= 1;
            right.height -= 1;
            frame.render_widget(
                Line::styled(safe_text(status.as_bytes()), colors.base.fg(palette.yellow)),
                Rect::new(left.x, left.bottom(), right.right() - left.x, 1),
            );
        }

        let jobs_loaded =
            pipeline.is_some_and(|pipeline| self.loaded_pipeline == Some(pipeline.id));
        let jobs = if jobs_loaded {
            self.jobs.as_slice()
        } else {
            &[]
        };
        let job_message = if let Some(error) = self.job_error.as_deref() {
            error
        } else if pipeline.is_none() {
            if github {
                "No workflow run selected."
            } else {
                "No pipeline selected."
            }
        } else if !jobs_loaded || busy && jobs.is_empty() {
            "Loading jobs…"
        } else if github {
            "No jobs in this run."
        } else {
            "No jobs in this pipeline."
        };
        let job = self.selected_job().filter(|_| jobs_loaded);

        if in_pipelines {
            let heading = if github { "Workflow runs" } else { "Pipelines" };
            let title = if self.scope.is_empty() {
                Cow::Borrowed(heading)
            } else {
                Cow::Owned(format!("{heading} · {}", safe_text(self.scope.as_bytes())))
            };
            let area = panel(frame, left, Borders::TOP, &title, true, colors);
            if self.pipelines.is_empty() {
                let message = if !status.is_empty() && !busy {
                    status
                } else if busy && github {
                    "Loading workflow runs…"
                } else if busy {
                    "Loading pipelines…"
                } else if github {
                    "No workflow runs. Press R to refresh."
                } else {
                    "No pipelines. Press R to refresh."
                };
                notice(frame, area, message, colors.muted());
            }
            for (y, index) in visible(area, self.pipelines.len(), self.pipeline_cursor) {
                let pipeline = &self.pipelines[index];
                let name = if github {
                    pipeline.name.as_deref().unwrap_or(&pipeline.reference)
                } else {
                    &pipeline.reference
                };
                let name = safe_text(name.as_bytes());
                frame.render_widget(
                    status_row(
                        &pipeline.status,
                        &name,
                        (!github).then_some(pipeline.id),
                        index == self.pipeline_cursor,
                        colors,
                    ),
                    row(area, y),
                );
            }
        } else {
            let artifacts = if github || jobs_loaded {
                self.artifacts()
            } else {
                &[]
            };
            let artifact_message = if github && pipeline.is_some() && artifacts.is_empty() {
                let empty = if self.run_artifacts_loaded {
                    "No run artifacts."
                } else {
                    "Loading run artifacts…"
                };
                Some(self.artifact_error.as_deref().unwrap_or(empty))
            } else {
                None
            };
            let artifact_focused = self.focus == Focus::Artifacts;
            let artifact_height = if (!artifacts.is_empty() || artifact_message.is_some())
                && (left.height >= 4 || artifact_focused && left.height >= 2)
            {
                let limit = (left.height / 2).max(2);
                1 + artifacts.len().max(1).min(usize::from(limit - 1)) as u16
            } else {
                0
            };
            left.height -= artifact_height;
            let area = panel(
                frame,
                left,
                Borders::TOP,
                "Jobs",
                self.focus == Focus::Jobs,
                colors,
            );
            if jobs.is_empty() {
                notice(frame, area, job_message, colors.muted());
            }
            for (y, index) in visible(area, jobs.len(), self.job_cursor) {
                let job = &jobs[index];
                let selected = index == self.job_cursor;
                let name = safe_text(job.name.as_bytes());
                let line = if github {
                    status_row(&job.status, &name, None, selected, colors)
                } else {
                    Line::from(vec![selection_mark(selected, colors), Span::raw(name)])
                        .style(colors.row(selected))
                };
                frame.render_widget(line, row(area, y));
            }
            if artifact_height > 0 {
                let area = panel(
                    frame,
                    Rect::new(left.x, left.bottom(), left.width, artifact_height),
                    Borders::TOP,
                    if github { "Run artifacts" } else { "Artifacts" },
                    artifact_focused,
                    colors,
                );
                if let Some(message) = artifact_message {
                    notice(frame, area, message, colors.muted());
                }
                for (y, index) in visible(area, artifacts.len(), self.artifact_cursor) {
                    let artifact = &artifacts[index];
                    let selected = artifact_focused && index == self.artifact_cursor;
                    frame.render_widget(
                        Line::from(vec![
                            selection_mark(selected, colors),
                            Span::raw(safe_text(artifact.filename.as_bytes())),
                        ])
                        .style(colors.row(selected)),
                        row(area, y),
                    );
                }
            }
        }

        let showing_log = !in_pipelines && (self.focus == Focus::Log || self.trace_job.is_some());
        let borders = Borders::TOP | Borders::LEFT;
        if showing_log {
            let title = job.map_or_else(
                || "Job log".into(),
                |job| format!("Job log · {}", safe_text(job.name.as_bytes())),
            );
            let area = panel(
                frame,
                right,
                borders,
                &title,
                self.focus == Focus::Log,
                colors,
            );
            self.draw_log(frame, area, colors);
        } else {
            let title = if in_pipelines && !self.scope.is_empty() {
                let heading = if github { "Run jobs" } else { "Pipeline jobs" };
                Cow::Owned(format!("{heading} · {}", safe_text(self.scope.as_bytes())))
            } else if github {
                pipeline.map_or(Cow::Borrowed("Run jobs"), |pipeline| {
                    let name = pipeline.name.as_deref().unwrap_or(&pipeline.reference);
                    Cow::Owned(format!(
                        "Run #{} · {}",
                        pipeline.id,
                        safe_text(name.as_bytes())
                    ))
                })
            } else if in_pipelines {
                Cow::Borrowed("Pipeline jobs")
            } else {
                Cow::Borrowed("Jobs")
            };
            let mut area = panel(frame, right, borders, &title, false, colors);
            if github
                && area.height > 1
                && let Some(pipeline) = pipeline.filter(|pipeline| pipeline.name.is_some())
            {
                frame.render_widget(
                    Line::from(vec![
                        Span::raw("Branch: "),
                        Span::raw(safe_text(pipeline.reference.as_bytes())),
                    ])
                    .style(colors.muted()),
                    row(area, 0),
                );
                area.y += 1;
                area.height -= 1;
            }
            if jobs.is_empty() {
                notice(frame, area, job_message, colors.muted());
            }
            let cursor = if in_pipelines { 0 } else { self.job_cursor };
            for (y, index) in visible(area, jobs.len(), cursor) {
                let job = &jobs[index];
                let name = safe_text(job.name.as_bytes());
                frame.render_widget(
                    status_row(
                        &job.status,
                        &name,
                        None,
                        !in_pipelines && index == cursor,
                        colors,
                    ),
                    row(area, y),
                );
            }
        }
        self.draw_modal(frame, colors);
    }

    fn draw_log(&mut self, frame: &mut Frame<'_>, area: Rect, colors: Colors) {
        let Some(trace) = self.trace.as_deref() else {
            self.log_scroll = 0;
            self.log_column = 0;
            let message = self.trace_error.as_deref().unwrap_or("Loading log…");
            notice(frame, area, message, colors.muted());
            return;
        };
        if trace.is_empty() {
            self.log_scroll = 0;
            self.log_column = 0;
            notice(frame, area, "This job has no log output.", colors.muted());
            return;
        }
        if area.is_empty() {
            return;
        }

        let height = usize::from(area.height);
        if self.log_scroll != 0 {
            // Count only enough lines to check this page, not the entire trace.
            let end = self.log_scroll.saturating_add(height);
            self.log_scroll = trace.lines().take(end).count().saturating_sub(height);
        }
        let lines: Vec<_> = trace
            .lines()
            .enumerate()
            .skip(self.log_scroll)
            .take(height)
            .map(|(index, line)| {
                let text = safe_text(line.as_bytes());
                if self.log_match == Some(index) {
                    Line::styled(text, Style::default().add_modifier(Modifier::REVERSED))
                } else {
                    Line::raw(text)
                }
            })
            .collect();
        if self.log_column != 0 {
            let width = lines.iter().map(Line::width).max().unwrap_or(0);
            let max_column = width.saturating_sub(usize::from(area.width));
            self.log_column = self.log_column.min(max_column).min(usize::from(u16::MAX));
        }
        frame.render_widget(
            Paragraph::new(lines)
                .style(colors.base)
                .scroll((0, self.log_column as u16)),
            area,
        );
    }

    fn draw_modal(&mut self, frame: &mut Frame<'_>, colors: Colors) {
        self.confirm_shown = false;
        let Some(modal) = &self.modal else {
            return;
        };
        let full = frame.area();
        if full.width < 3 || full.height < 3 {
            return;
        }
        let height = full.height.min(7);
        let width = full.width.min(60);
        let area = Rect::new(
            full.x + (full.width - width) / 2,
            full.y + (full.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let (title, help) = match modal {
            Modal::Variables { .. } => (" Job variable ", " Enter Save · Esc Back "),
            Modal::Confirm { action } if self.cancel_is_run(*action) => {
                (" Confirm run cancellation ", " Enter Confirm · Esc Back ")
            }
            Modal::Confirm { .. } => (" Confirm job action ", " Enter Confirm · Esc Back "),
        };
        let block = colors
            .palette
            .block(Borders::ALL)
            .style(colors.base)
            .border_style(colors.active())
            .title(title)
            .title_bottom(help);
        let mut inner = block.inner(area);
        frame.render_widget(block, area);

        match modal {
            Modal::Variables { input } => {
                let (key, masked) =
                    input
                        .split_once('=')
                        .map_or((input.as_str(), ""), |(key, value)| {
                            (
                                key,
                                if value.is_empty() {
                                    "="
                                } else {
                                    "=••••"
                                },
                            )
                        });
                frame.render_widget(
                    Line::from(vec![
                        Span::raw(safe_text(key.as_bytes())),
                        Span::raw(masked),
                        Span::styled("▏", colors.active()),
                    ])
                    .style(colors.row(true)),
                    row(inner, 0),
                );
                inner.y += 1;
                inner.height = inner.height.saturating_sub(1);
                notice(
                    frame,
                    inner,
                    "Use KEY=value. Values are hidden. Press v to add another.",
                    colors.muted(),
                );
            }
            Modal::Confirm { action } => {
                let label = action_label(*action);
                let (target, name) = if self.cancel_is_run(*action) {
                    let Some(run) = self.pipelines.get(self.pipeline_cursor) else {
                        return;
                    };
                    (
                        format!("{label} workflow run #{}?", run.id),
                        run.name.as_deref().unwrap_or(&run.reference),
                    )
                } else {
                    let Some(job) = self.selected_job() else {
                        return;
                    };
                    (format!("{label} job #{}?", job.id), job.name.as_str())
                };
                if usize::from(inner.width) < target.len() || inner.height < 2 {
                    notice(frame, inner, "Resize to confirm.", colors.muted());
                    return;
                }
                frame.render_widget(Line::styled(target, colors.base), row(inner, 0));
                inner.y += 1;
                inner.height -= 1;
                frame.render_widget(
                    Line::raw(safe_text(name.as_bytes())).style(colors.base),
                    row(inner, 0),
                );
                if inner.height > 1 {
                    frame.render_widget(
                        Line::styled(safe_text(self.scope.as_bytes()), colors.muted()),
                        row(inner, 1),
                    );
                }
                self.confirm_shown = true;
            }
        }
    }
}

fn panel(
    frame: &mut Frame<'_>,
    area: Rect,
    borders: Borders,
    title: &str,
    focused: bool,
    colors: Colors,
) -> Rect {
    let style = if focused {
        colors.active()
    } else {
        colors.muted()
    };
    let block = colors
        .palette
        .block(borders)
        .border_style(style)
        .title(Line::styled(
            format!(" {}{title} ", if focused { "› " } else { "" }),
            style,
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn visible(area: Rect, len: usize, cursor: usize) -> impl Iterator<Item = (u16, usize)> {
    let height = if area.width == 0 { 0 } else { area.height };
    let first = (cursor + 1).min(len).saturating_sub(usize::from(height));
    (0..height).zip(first..len)
}

fn row(area: Rect, y: u16) -> Rect {
    Rect::new(area.x, area.y + y, area.width, u16::from(y < area.height))
}

fn notice(frame: &mut Frame<'_>, area: Rect, message: &str, style: Style) {
    frame.render_widget(
        Paragraph::new(safe_text(message.as_bytes()))
            .style(style)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn selection_mark(selected: bool, colors: Colors) -> Span<'static> {
    Span::styled(if selected { "› " } else { "  " }, colors.active())
}

fn status_row<'a>(
    status: &'a str,
    name: &'a str,
    pipeline_id: Option<u64>,
    selected: bool,
    colors: Colors,
) -> Line<'a> {
    let palette = colors.palette;
    let (icon, label, color) = match status {
        "success" => ("✓ ", status, palette.green),
        "failed" | "failure" => ("× ", status, palette.red),
        "timed_out" => ("× ", "timed out", palette.red),
        "startup_failure" => ("× ", "start failed", palette.red),
        "running" | "in_progress" => ("▶ ", "running", palette.accent),
        "manual" => ("◇ ", status, palette.yellow),
        "action_required" => ("◇ ", "needs action", palette.yellow),
        "pending"
        | "created"
        | "preparing"
        | "scheduled"
        | "waiting_for_resource"
        | "queued"
        | "requested"
        | "waiting" => ("◷ ", status, palette.yellow),
        "canceled" | "canceling" | "cancelled" => ("⊘ ", status, palette.orange),
        "skipped" | "neutral" | "stale" | "completed" => ("– ", status, palette.muted),
        _ => ("? ", status, palette.foreground),
    };
    let status_style = Style::default().fg(color);
    let mut spans = Vec::with_capacity(5 + usize::from(pipeline_id.is_some()));
    spans.push(selection_mark(selected, colors));
    if let Some(id) = pipeline_id {
        spans.push(Span::raw(format!("#{id} ")));
    }
    spans.extend([
        Span::styled(icon, status_style),
        Span::styled(safe_text(label.as_bytes()), status_style),
        Span::raw("  "),
        Span::raw(name),
    ]);
    Line::from(spans).style(colors.row(selected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Job, Pipeline};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn render(tab: &mut Pipelines, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(90, height)).unwrap();
        terminal
            .draw(|frame| {
                tab.draw(
                    frame,
                    Rect::new(0, 0, 28, height),
                    Rect::new(28, 0, 62, height),
                    Settings::default(),
                    Palette::default(),
                );
            })
            .unwrap();
        terminal
    }

    fn text(buffer: &Buffer, x: std::ops::Range<u16>, y: std::ops::Range<u16>) -> String {
        y.map(|y| {
            x.clone()
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    #[test]
    fn pipeline_preview_and_selected_job_keep_status_visible_above_artifacts() {
        let mut tab = Pipelines {
            pipelines: vec![Pipeline {
                id: 42,
                name: None,
                reference: "main".into(),
                status: "failed".into(),
            }],
            jobs: vec![Job {
                id: 15,
                name: "verify".into(),
                status: "failed".into(),
                artifacts: vec![crate::review::pipeline_api::Artifact {
                    filename: "report.zip".into(),
                    kind: "archive",
                    github_id: None,
                }],
            }],
            loaded_pipeline: Some(42),
            scope: "team/app".into(),
            focus: Focus::Pipelines,
            ..Pipelines::default()
        };
        let preview = render(&mut tab, 8);
        let preview = preview.backend().buffer();
        assert!(text(preview, 0..28, 0..1).contains("team/app"));
        assert!(text(preview, 28..90, 1..8).contains("failed  verify"));

        tab.focus = Focus::Jobs;
        let jobs = render(&mut tab, 8);
        let buffer = jobs.backend().buffer();
        let left = text(buffer, 0..28, 0..8);
        assert!(left.find("verify").unwrap() < left.find("Artifacts").unwrap());
        assert!(left.contains("report.zip"));
        let row = text(buffer, 28..90, 1..2);
        let status = row.chars().position(|c| c == 'f').unwrap() as u16;
        assert_eq!(buffer[(28 + status, 1)].fg, Palette::default().red);
    }

    #[test]
    fn workflow_run_name_and_status_fit_beside_the_jobs_preview() {
        let mut tab = Pipelines {
            kind: Kind::Github,
            pipelines: vec![Pipeline {
                id: 12345678901,
                name: Some("Build and publish".into()),
                reference: "release".into(),
                status: "action_required".into(),
            }],
            jobs: vec![Job {
                id: 15,
                name: "verify".into(),
                status: "timed_out".into(),
                artifacts: Vec::new(),
            }],
            loaded_pipeline: Some(12345678901),
            ..Pipelines::default()
        };
        let terminal = render(&mut tab, 8);
        let buffer = terminal.backend().buffer();
        assert!(text(buffer, 0..28, 0..1).contains("Workflow runs"));
        let run = text(buffer, 0..28, 1..2);
        let status = run.chars().position(|c| c == 'n').unwrap() as u16;
        assert!(run.contains("needs action  Build"));
        assert_eq!(buffer[(status, 1)].fg, Palette::default().yellow);

        let preview = text(buffer, 28..90, 0..8);
        assert!(preview.contains("Build and publish"));
        assert!(preview.contains("Branch: release"));
        let job = text(buffer, 28..90, 2..3);
        let status = job.chars().position(|c| c == 't').unwrap() as u16;
        assert!(job.contains("timed out  verify"));
        assert_eq!(buffer[(28 + status, 2)].fg, Palette::default().red);
    }

    #[test]
    fn workflow_run_artifacts_remain_visible_under_the_jobs() {
        let mut tab = Pipelines {
            kind: Kind::Github,
            pipelines: vec![Pipeline {
                id: 42,
                name: Some("Build".into()),
                reference: "main".into(),
                status: "success".into(),
            }],
            jobs: vec![Job {
                id: 15,
                name: "verify".into(),
                status: "success".into(),
                artifacts: Vec::new(),
            }],
            loaded_pipeline: Some(42),
            run_artifacts_loaded: true,
            run_artifacts: vec![crate::review::pipeline_api::Artifact {
                filename: "test-report".into(),
                kind: "archive",
                github_id: Some(17),
            }],
            focus: Focus::Jobs,
            ..Pipelines::default()
        };

        let terminal = render(&mut tab, 8);
        let left = text(terminal.backend().buffer(), 0..28, 0..8);
        assert!(left.find("verify").unwrap() < left.find("Run artifacts").unwrap());
        assert!(left.contains("test-report"));
    }

    #[test]
    fn workflow_cancellation_confirms_the_run_without_a_selected_job() {
        let mut tab = Pipelines {
            kind: Kind::Github,
            pipelines: vec![Pipeline {
                id: 42,
                name: Some("Publish release".into()),
                reference: "main".into(),
                status: "in_progress".into(),
            }],
            modal: Some(Modal::Confirm {
                action: crate::pipeline::Action::Cancel,
            }),
            ..Pipelines::default()
        };

        let terminal = render(&mut tab, 9);
        let modal = text(terminal.backend().buffer(), 15..75, 1..8);
        assert!(modal.contains("Cancel workflow run #42?"));
        assert!(modal.contains("Publish release"));
        assert!(tab.confirm_shown);
    }

    #[test]
    fn last_log_line_remains_visible_when_scroll_exceeds_the_viewport() {
        let mut tab = Pipelines {
            focus: Focus::Log,
            trace: Some("first line\nsecond line\nthird line\nlast line\n".into()),
            log_scroll: usize::MAX,
            ..Pipelines::default()
        };
        let terminal = render(&mut tab, 3);
        assert_eq!(tab.log_scroll, 2);
        let log = text(terminal.backend().buffer(), 28..90, 0..3);
        assert!(log.contains("third line") && log.contains("last line"));
        assert!(!log.contains("second line"));
    }

    #[test]
    fn horizontal_log_scroll_stops_at_the_last_visible_column() {
        let mut tab = Pipelines {
            focus: Focus::Log,
            trace: Some(format!("{}right edge", "x".repeat(80))),
            log_column: usize::MAX,
            ..Pipelines::default()
        };
        let terminal = render(&mut tab, 5);
        assert_eq!(tab.log_column, 29);
        let log = text(terminal.backend().buffer(), 28..90, 0..5);
        assert!(log.contains("right edge"));
    }

    #[test]
    fn confirmation_only_enables_enter_when_the_target_fits() {
        let mut tab = Pipelines {
            jobs: vec![Job {
                id: 761,
                name: "deploy production".into(),
                status: "running".into(),
                artifacts: Vec::new(),
            }],
            modal: Some(Modal::Confirm {
                action: crate::pipeline::Action::Cancel,
            }),
            ..Pipelines::default()
        };

        let wide = render(&mut tab, 9);
        let screen = text(wide.backend().buffer(), 0..90, 0..9);
        assert!(screen.contains("Cancel job #761?"));
        assert!(screen.contains("deploy production"));
        assert!(tab.confirm_shown);

        render(&mut tab, 3);
        assert!(!tab.confirm_shown);
    }

    #[test]
    fn variable_entry_masks_everything_after_the_first_equals_sign() {
        let mut tab = Pipelines {
            modal: Some(Modal::Variables {
                input: "TOKEN=secret=still-secret".into(),
            }),
            ..Pipelines::default()
        };
        let terminal = render(&mut tab, 10);
        let screen = text(terminal.backend().buffer(), 0..90, 0..10);
        assert!(screen.contains("TOKEN="));
        assert!(!screen.contains("secret"));
    }
}
