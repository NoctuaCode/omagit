use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::Line,
    widgets::{List, ListState, Paragraph, Wrap},
};

use super::{
    browse::{draw_graph, draw_patch, graph_rows, highlight_hunk, jump_hunk},
    fuzzy_match, header_tab, picker_popup, popup,
};
use crate::{
    config::{Config, DiffLayout, ProviderProfile},
    diff,
    history::Commit,
    provider::{
        Actor, BranchProtection, HostedBranch, HostedCommit, HostedFile, Issue, IssueAction,
        Mutation, Project, ProjectSetting, ProviderClient, ProviderKind, Review, ReviewAction,
        Variable,
    },
    status,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Status,
    Commits,
    Branches,
    Reviews,
    Issues,
    Stash,
    Settings,
}

impl Tab {
    fn name(self, kind: ProviderKind) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Commits => "Commits",
            Self::Branches => "Branches",
            Self::Issues => "Issues",
            Self::Reviews if matches!(kind, ProviderKind::GitHub) => "Pull Requests",
            Self::Reviews => "Merge Requests",
            Self::Stash => "Stash",
            Self::Settings => "Settings",
        }
    }
}

#[derive(Clone)]
struct Session {
    client: Arc<ProviderClient>,
    actor: Actor,
    kind: ProviderKind,
    host: String,
}

#[derive(Clone)]
struct Context {
    session: Session,
    project: Project,
}

struct Settings {
    protections: Vec<BranchProtection>,
    variables: Vec<Variable>,
    unavailable: Vec<&'static str>,
}

enum Page {
    Commits(Vec<HostedCommit>),
    Branches(Vec<HostedBranch>),
    Reviews(Vec<Review>),
    Issues(Vec<Issue>),
    Settings(Settings),
    LocalRequired,
}

enum View {
    LocalReviews,
    CheckoutProjects,
    Profiles,
    Projects(Session, Vec<Project>),
    Project(Context, Option<Page>),
}

struct Detail {
    text: String,
    files: Vec<HostedFile>,
    review: Option<Review>,
}

enum Event {
    CheckoutProjectsUnavailable(String),
    Profiles(Vec<(String, ProviderProfile)>, String),
    LocalReviews(Context, Vec<Review>),
    Projects {
        session: Session,
        page: crate::provider::ProjectPage,
        append: bool,
    },
    Page(Page),
    Detail(Detail),
    BranchGraph(Vec<String>),
    Protection(usize, BranchProtection),
    Applied(Mutation),
    OpenLocal(PathBuf),
}

type Job = Box<dyn FnOnce(String) -> Result<Event, String> + Send>;
struct Prompt {
    title: String,
    input: bool,
    hidden: bool,
    run: Job,
}

pub(super) enum Exit {
    Stay,
    Command,
    ProjectUnavailable(String),
    Picker,
    Quit,
    Local(PathBuf),
}

pub(super) struct Hosted {
    launch: PathBuf,
    profiles: Vec<(String, ProviderProfile)>,
    view: View,
    tab: Tab,
    settings_available: bool,
    settings_probe: Option<Receiver<bool>>,
    layout: DiffLayout,
    filter: String,
    filters: Vec<(Tab, String)>,
    editing_filter: Option<String>,
    next_project_page: Option<u32>,
    list: ListState,
    focus: bool,
    help: bool,
    busy: Option<Receiver<Result<Event, String>>>,
    write_pending: bool,
    problem: String,
    detail: Option<Detail>,
    branch_graph: Option<Vec<String>>,
    detail_requested: bool,
    file: usize,
    patch: Option<diff::Patch>,
    scroll: (u16, u16),
    show_diff: bool,
    prompt: Option<Prompt>,
    fields: String,
    local: Option<PathBuf>,
    source: Option<HostedBranch>,
    local_reviews: bool,
}

impl Hosted {
    pub(super) fn new(launch: PathBuf, local: Option<PathBuf>, layout: DiffLayout) -> Self {
        let mut hosted = Self::new_view(launch, local, layout, View::Profiles);
        hosted.load_profiles();
        hosted
    }

    pub(super) fn checkout_projects(launch: PathBuf, root: PathBuf, layout: DiffLayout) -> Self {
        let mut hosted = Self::new_view(launch, Some(root.clone()), layout, View::CheckoutProjects);
        hosted.work(move || {
            let projects = checkout_profile(&root)
                .and_then(|profile| connect(&profile))
                .and_then(|session| {
                    let page = session.client.projects_page(1).map_err(err)?;
                    Ok(Event::Projects {
                        session,
                        page,
                        append: false,
                    })
                });
            Ok(projects.unwrap_or_else(Event::CheckoutProjectsUnavailable))
        });
        hosted
    }

    pub(super) fn projects(&self) -> Option<Self> {
        let session = self.context()?.session.clone();
        let mut hosted = Self::new_view(
            self.launch.clone(),
            self.local.clone(),
            self.layout,
            View::Projects(session, Vec::new()),
        );
        hosted.next_project_page = Some(1);
        hosted.next_projects_page();
        Some(hosted)
    }

    fn load_profiles(&mut self) {
        self.work(|| {
            let (profiles, warning) = profiles();
            Ok(Event::Profiles(profiles, warning))
        });
    }

    pub(super) fn local_reviews(
        launch: PathBuf,
        root: PathBuf,
        layout: DiffLayout,
        filter: String,
    ) -> Self {
        let mut hosted = Self::new_view(launch, Some(root), layout, View::LocalReviews);
        hosted.local_reviews = true;
        hosted.tab = Tab::Reviews;
        hosted.filter = filter;
        hosted.connect_reviews();
        hosted
    }

    fn new_view(launch: PathBuf, local: Option<PathBuf>, layout: DiffLayout, view: View) -> Self {
        Self {
            launch,
            profiles: Vec::new(),
            view,
            tab: Tab::Commits,
            settings_available: false,
            settings_probe: None,
            layout,
            filter: String::new(),
            filters: Vec::new(),
            editing_filter: None,
            list: ListState::default(),
            next_project_page: None,
            focus: false,
            help: false,
            busy: None,
            problem: String::new(),
            detail: None,
            branch_graph: None,
            detail_requested: false,
            file: 0,
            patch: None,
            write_pending: false,
            scroll: (0, 0),
            show_diff: true,
            prompt: None,
            fields: String::new(),
            local,
            source: None,
            local_reviews: false,
        }
    }

    fn connect_reviews(&mut self) {
        let root = self.local.clone().unwrap();
        self.problem.clear();
        self.work(move || {
            let (profile, path) = review_target(&root)?;
            let session = connect(&profile)?;
            let project = session.client.project_by_path(&path).map_err(err)?;
            let reviews = session.client.reviews(&project).map_err(err)?;
            Ok(Event::LocalReviews(Context { session, project }, reviews))
        });
    }

    pub(super) fn project_label(&self) -> Option<&str> {
        self.context().map(|ctx| ctx.project.web_url.as_str())
    }

    pub(super) fn picking(&self) -> bool {
        matches!(
            self.view,
            View::Profiles | View::CheckoutProjects | View::Projects(..)
        )
    }

    pub(super) fn filter(&self) -> &str {
        &self.filter
    }

    pub(super) fn tab_direction(&self, key: KeyCode) -> Option<bool> {
        if self.focus
            || self.help
            || self.prompt.is_some()
            || self.editing_filter.is_some()
            || self.writing()
        {
            return None;
        }
        match key {
            KeyCode::Right | KeyCode::Char('l') => Some(true),
            KeyCode::Left | KeyCode::Char('h') => Some(false),
            _ => None,
        }
    }

    pub(super) fn set_source(&mut self, name: String, sha: String) {
        self.source = Some(HostedBranch { name, sha });
    }

    fn work(&mut self, run: impl FnOnce() -> Result<Event, String> + Send + 'static) {
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(run());
        });
        self.busy = Some(receive);
    }

    pub(super) fn writing(&self) -> bool {
        self.write_pending
    }

    pub(super) fn abandon_pending_read(&mut self) -> bool {
        !self.write_pending && self.busy.take().is_some()
    }

    pub(super) fn update(&mut self) -> (bool, Exit) {
        let settings_changed = match self.settings_probe.as_ref().map(Receiver::try_recv) {
            Some(Ok(available)) => {
                self.settings_probe = None;
                self.settings_available = available;
                available
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.settings_probe = None;
                false
            }
            _ => false,
        };
        let Some(job) = &self.busy else {
            return (settings_changed, Exit::Stay);
        };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return (settings_changed, Exit::Stay),
            Err(TryRecvError::Disconnected) => {
                Err("Worker stopped; operation outcome is unknown".into())
            }
        };
        self.busy = None;
        self.write_pending = false;
        match result {
            Ok(Event::CheckoutProjectsUnavailable(problem)) => {
                return (true, Exit::ProjectUnavailable(problem));
            }
            Ok(Event::Profiles(profiles, warning)) => {
                self.profiles = profiles
                    .into_iter()
                    .map(|(name, profile)| {
                        let label = match profile_url(&profile) {
                            Some(url) => format!(
                                "{name} · {}",
                                url.as_str()
                                    .trim_start_matches("https://")
                                    .trim_end_matches('/')
                            ),
                            None => format!("{name} · Invalid host"),
                        };
                        (label, profile)
                    })
                    .collect();
                self.problem = warning;
                self.clear_selection();
            }
            Ok(Event::LocalReviews(ctx, reviews)) => {
                self.view = View::Project(ctx, Some(Page::Reviews(reviews)));
                self.clear_selection();
                self.load_detail();
            }
            Ok(Event::Projects {
                session,
                page,
                append,
            }) => {
                self.next_project_page = page.next_page;
                if append && let View::Projects(_, projects) = &mut self.view {
                    for project in page.projects {
                        if !projects.iter().any(|old| old.id == project.id) {
                            projects.push(project);
                        }
                    }
                    if self.list.selected().is_none() {
                        self.clear_selection();
                    }
                } else {
                    self.view = View::Projects(session, page.projects);
                    self.filter.clear();
                    self.clear_selection();
                }
            }
            Ok(Event::Page(page)) => {
                if let View::Project(_, current) = &mut self.view {
                    *current = Some(page);
                }
                self.clear_selection();
                self.load_detail();
            }
            Ok(Event::Detail(detail)) => {
                self.detail = Some(detail);
                self.select_file(0);
            }
            Ok(Event::BranchGraph(rows)) => self.branch_graph = Some(rows),
            Ok(Event::Protection(index, rule)) => {
                if let View::Project(_, Some(Page::Settings(settings))) = &mut self.view {
                    settings.protections[index] = rule;
                }
                self.detail_requested = false;
                self.load_detail();
            }
            Ok(Event::Applied(result)) => {
                self.problem = match result {
                    Mutation::Applied => "Provider confirmed the change".into(),
                    Mutation::Created(number) => format!("Provider created #{number}"),
                    Mutation::Scheduled => {
                        "Provider scheduled the change; it is not complete".into()
                    }
                };
                self.load_page();
            }
            Ok(Event::OpenLocal(path)) => return (true, Exit::Local(path)),
            Err(error) => self.problem = clean(&error),
        }
        (true, Exit::Stay)
    }

    fn context(&self) -> Option<&Context> {
        if let View::Project(ctx, _) = &self.view {
            Some(ctx)
        } else {
            None
        }
    }

    fn rows(&self) -> Vec<String> {
        match &self.view {
            View::LocalReviews | View::CheckoutProjects => Vec::new(),
            View::Profiles => self
                .profiles
                .iter()
                .map(|(label, _)| label.clone())
                .collect(),
            View::Projects(_, projects) => projects.iter().map(|item| item.path.clone()).collect(),
            View::Project(_, Some(page)) => match page {
                Page::Commits(items) => items
                    .iter()
                    .map(|item| format!("{} {}", short(&item.sha), item.title))
                    .collect(),
                Page::Branches(items) => items.iter().map(|item| item.name.clone()).collect(),
                Page::Reviews(items) => items
                    .iter()
                    .map(|item| format!("#{} {} [{}]", item.number, item.title, item.state))
                    .collect(),
                Page::Issues(items) => items
                    .iter()
                    .map(|item| format!("#{} {} [{}]", item.number, item.title, item.state))
                    .collect(),
                Page::Settings(settings) => settings
                    .protections
                    .iter()
                    .map(|rule| format!("Protection · {}", rule.name))
                    .chain(settings.variables.iter().map(|variable| {
                        format!(
                            "Variable · {}{}",
                            variable.key,
                            variable
                                .scope
                                .as_ref()
                                .map(|s| format!(" [{s}]"))
                                .unwrap_or_default()
                        )
                    }))
                    .collect(),
                Page::LocalRequired => Vec::new(),
            },
            View::Project(_, None) => Vec::new(),
        }
    }

    fn matches(&self) -> Vec<(usize, String)> {
        let filter = self.filter.to_lowercase();
        self.rows()
            .into_iter()
            .enumerate()
            .filter(|(_, name)| {
                if self.picking() {
                    fuzzy_match(name, &filter)
                } else {
                    filter.is_empty() || name.to_lowercase().contains(&filter)
                }
            })
            .collect()
    }

    fn selected(&self) -> Option<usize> {
        self.matches().get(self.list.selected()?).map(|(i, _)| *i)
    }

    fn clear_selection(&mut self) {
        self.list = ListState::default().with_selected((!self.matches().is_empty()).then_some(0));
        self.clear_detail();
    }

    fn clear_detail(&mut self) {
        self.detail = None;
        self.branch_graph = None;
        self.detail_requested = false;
        self.file = 0;
        self.patch = None;
        self.scroll = (0, 0);
        self.show_diff = true;
    }

    fn load_page(&mut self) {
        let Some(ctx) = self.context().cloned() else {
            return;
        };
        self.clear_detail();
        if let View::Project(_, page) = &mut self.view {
            *page = None;
        }
        let tab = self.tab;
        self.work(move || {
            let Context {
                session: Session { client, .. },
                project,
            } = ctx;
            let result = match tab {
                Tab::Commits => client
                    .commits(&project, project.default_branch.as_deref())
                    .map(Page::Commits),
                Tab::Branches => client.branches(&project).map(Page::Branches),
                Tab::Reviews => client.reviews(&project).map(Page::Reviews),
                Tab::Issues => client.issues(&project).map(Page::Issues),
                Tab::Settings => {
                    let protections = client.protected_branches(&project);
                    let variables = client.variables(&project);
                    let secrets = if matches!(ctx.session.kind, ProviderKind::GitHub) {
                        Some(client.secrets(&project))
                    } else {
                        None
                    };
                    let mut unavailable = Vec::new();
                    if protections.is_err() {
                        unavailable.push("branch protections");
                    }
                    if variables.is_err() {
                        unavailable.push("variables");
                    }
                    if secrets.as_ref().is_some_and(Result::is_err) {
                        unavailable.push("secrets");
                    }
                    let mut values = variables.unwrap_or_default();
                    values.extend(secrets.and_then(Result::ok).unwrap_or_default());
                    Ok(Page::Settings(Settings {
                        protections: protections.unwrap_or_default(),
                        variables: values,
                        unavailable,
                    }))
                }
                Tab::Status | Tab::Stash => Ok(Page::LocalRequired),
            };
            result.map(Event::Page).map_err(err)
        });
    }

    fn load_detail(&mut self) {
        if self.detail_requested || self.busy.is_some() {
            return;
        }
        let Some(index) = self.selected() else { return };
        let View::Project(ctx, Some(page)) = &self.view else {
            return;
        };
        let ctx = ctx.clone();
        self.detail_requested = true;
        match page {
            Page::Commits(items) => {
                let item = &items[index];
                let text = format!(
                    "{}\n{} · {}\n{}",
                    item.sha, item.author, item.date, item.title
                );
                let sha = item.sha.clone();
                self.work(move || {
                    ctx.session
                        .client
                        .commit_files(&ctx.project, &sha)
                        .map(|files| {
                            Event::Detail(Detail {
                                text,
                                files,
                                review: None,
                            })
                        })
                        .map_err(err)
                });
            }
            Page::Branches(items) => {
                let branch = &items[index];
                let sha = branch.sha.clone();
                self.work(move || {
                    let commits = ctx
                        .session
                        .client
                        .commits(&ctx.project, Some(&sha))
                        .map_err(err)?;
                    let commits: Vec<_> = commits
                        .into_iter()
                        .map(|item| Commit {
                            oid: item.sha,
                            parents: item.parents,
                            subject: item.title,
                            author: item.author,
                            date: item.date,
                        })
                        .collect();
                    Ok(Event::BranchGraph(graph_rows(&commits)))
                });
            }
            Page::Reviews(items) => {
                let number = items[index].number;
                self.work(move || {
                    let client = &ctx.session.client;
                    let review = client.review(&ctx.project, number).map_err(err)?;
                    let files = client.review_files(&ctx.project, &review).map_err(err)?;
                    let comments = client.review_comments(&ctx.project, number).map_err(err)?;
                    let assignees = review
                        .assignees
                        .iter()
                        .map(|actor| format!("{} ({})", actor.login, actor.id))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let text = format!(
                        "{} [{}]\n{} → {}\nHead: {}\nMerge status: {}\nAssignees: {}\n\n{}\n\n{}",
                        review.title,
                        review.state,
                        review.source_branch,
                        review.target_branch,
                        review.head_sha,
                        review.merge_status.as_deref().unwrap_or("Unavailable"),
                        assignees,
                        review.description.as_deref().unwrap_or("No description"),
                        comment_text(comments)
                    );
                    let approval = client.approval_status(&ctx.project, &review).map_or_else(
                        |_| "Approval state unavailable".into(),
                        |approval| {
                            format!(
                                "Actor approved: {} · reviewed: {} · rules satisfied: {}",
                                approval.actor_approved,
                                approval.reviewed_head.as_deref().unwrap_or("Unavailable"),
                                yes_no(approval.rules_satisfied)
                            )
                        },
                    );
                    Ok(Event::Detail(Detail {
                        text: format!("{approval}\n\n{text}"),
                        files,
                        review: Some(review),
                    }))
                });
            }
            Page::Issues(items) => {
                let item = &items[index];
                let number = item.number;
                let text = format!(
                    "{} [{}]\n{}\n\n{}",
                    item.title,
                    item.state,
                    item.author,
                    item.description.as_deref().unwrap_or("No description")
                );
                self.work(move || {
                    let comments = ctx
                        .session
                        .client
                        .issue_comments(&ctx.project, number)
                        .map_err(err)?;
                    Ok(Event::Detail(Detail {
                        text: format!("{text}\n\n{}", comment_text(comments)),
                        files: Vec::new(),
                        review: None,
                    }))
                });
            }
            Page::Settings(settings) => {
                let text = if let Some(rule) = settings.protections.get(index) {
                    if matches!(ctx.session.kind, ProviderKind::GitHub)
                        && rule.required_signatures.is_none()
                        && rule.allow_force_push.is_none()
                        && self.detail.is_none()
                    {
                        let name = rule.name.clone();
                        self.detail = Some(Detail {
                            text: "Loading protection details…".into(),
                            files: Vec::new(),
                            review: None,
                        });
                        self.work(move || {
                            ctx.session
                                .client
                                .branch_protection(&ctx.project, &name)
                                .map(|rule| Event::Protection(index, rule))
                                .map_err(err)
                        });
                        return;
                    }
                    format!(
                        "Branch: {}\nAllow force push: {}\nRequire code-owner approval: {}\nRequire signatures: {}\nInherited: {}",
                        rule.name,
                        yes_no(rule.allow_force_push),
                        yes_no(rule.code_owner_approval),
                        yes_no(rule.required_signatures),
                        rule.inherited
                    )
                } else {
                    let variable = &settings.variables[index - settings.protections.len()];
                    format!(
                        "Key: {}\nScope: {}\nValue: {}",
                        variable.key,
                        variable.scope.as_deref().unwrap_or("Repository"),
                        if variable.secret {
                            "[hidden]"
                        } else {
                            variable.value.as_deref().unwrap_or("Unavailable")
                        }
                    )
                };
                self.detail = Some(Detail {
                    text,
                    files: Vec::new(),
                    review: None,
                });
            }
            Page::LocalRequired => {}
        }
    }

    fn select_file(&mut self, file: usize) {
        self.file = file;
        self.scroll = (0, 0);
        self.patch = self
            .detail
            .as_ref()
            .and_then(|detail| detail.files.get(file))
            .and_then(|file| file.patch.as_ref())
            .map(|patch| diff::parse(patch.as_bytes()));
    }

    fn open_selected(&mut self) {
        let Some(index) = self.selected() else { return };
        self.problem.clear();
        match &self.view {
            View::Profiles => {
                let (_, profile) = self.profiles[index].clone();
                self.work(move || {
                    let session = connect(&profile)?;
                    let page = session.client.projects_page(1).map_err(err)?;
                    Ok(Event::Projects {
                        session,
                        page,
                        append: false,
                    })
                });
            }
            View::Projects(session, items) => {
                let project = items[index].clone();
                let ctx = Context {
                    session: session.clone(),
                    project,
                };
                self.view = View::Project(ctx.clone(), None);
                self.tab = if self.source.is_some() {
                    Tab::Branches
                } else {
                    Tab::Commits
                };
                self.settings_available = false;
                self.filter.clear();
                self.filters.clear();
                self.clear_selection();
                let (send, receive) = mpsc::channel();
                thread::spawn(move || {
                    let client = &ctx.session.client;
                    let available = client.protected_branches(&ctx.project).is_ok()
                        || client.variables(&ctx.project).is_ok()
                        || matches!(ctx.session.kind, ProviderKind::GitHub)
                            && client.secrets(&ctx.project).is_ok();
                    let _ = send.send(available);
                });
                self.settings_probe = Some(receive);
                self.load_page();
            }
            View::Project(_, _) => self.focus = true,
            View::LocalReviews | View::CheckoutProjects => {}
        }
    }

    fn tabs(&self) -> &[Tab] {
        const TABS: [Tab; 7] = [
            Tab::Status,
            Tab::Commits,
            Tab::Branches,
            Tab::Reviews,
            Tab::Issues,
            Tab::Stash,
            Tab::Settings,
        ];
        &TABS[..if self.settings_available {
            TABS.len()
        } else {
            TABS.len() - 1
        }]
    }

    fn switch_tab(&mut self, forward: bool) {
        if !matches!(self.view, View::Project(..)) {
            return;
        }
        let tabs = self.tabs();
        let index = tabs.iter().position(|&tab| tab == self.tab).unwrap_or(0);
        let next = tabs[(index + if forward { 1 } else { tabs.len() - 1 }) % tabs.len()];
        if let Some((_, filter)) = self.filters.iter_mut().find(|(tab, _)| *tab == self.tab) {
            filter.clone_from(&self.filter);
        } else {
            self.filters.push((self.tab, self.filter.clone()));
        }
        self.tab = next;
        self.filter = self
            .filters
            .iter()
            .find(|(tab, _)| *tab == next)
            .map(|(_, filter)| filter.clone())
            .unwrap_or_default();
        self.problem.clear();
        self.load_page();
    }

    fn mutation(&mut self, key: char) {
        let View::Project(ctx, Some(page)) = &self.view else {
            return;
        };
        let ctx = ctx.clone();
        let selected = self.selected();
        let action = match page {
            Page::Issues(items) => issue_action(ctx, key, selected.map(|i| &items[i])),
            Page::Reviews(items) => {
                let item = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.review.as_ref())
                    .or_else(|| selected.map(|i| &items[i]));
                if key == 'I' {
                    item.and_then(|review| {
                        self.detail
                            .as_ref()
                            .and_then(|detail| detail.files.get(self.file))
                            .and_then(|file| inline_prompt(ctx, review, file))
                    })
                } else if key == 'w' {
                    item.map(|review| match self.local.clone() {
                        Some(root) => worktree_prompt(ctx, review, root),
                        None => clone_prompt(ctx, self.launch.clone()),
                    })
                } else {
                    review_action(ctx, key, item)
                }
            }
            Page::Branches(_) if key == 'n' && self.source.is_some() => Some(create_review(
                ctx,
                self.source.as_ref().unwrap(),
                self.local.clone(),
            )),
            Page::Branches(_) if key == 'P' => self
                .source
                .as_ref()
                .zip(self.local.clone())
                .map(|(source, root)| publish_branch(ctx, source, root)),
            Page::Branches(items) if key == 'n' => {
                selected.map(|i| create_review(ctx, &items[i], None))
            }
            Page::Settings(settings) => settings_action(ctx, key, settings, selected),
            Page::LocalRequired if key == 'o' => {
                if let Some(path) = self.local.clone() {
                    Some(Prompt {
                        title: format!(
                            "Open existing local checkout?\n{}\nUse n instead to clone this hosted project.",
                            clean(&path.to_string_lossy())
                        ),
                        input: false,
                        hidden: false,
                        run: Box::new(move |_| {
                            require_matching_checkout(&path, &ctx.project)?;
                            Ok(Event::OpenLocal(path))
                        }),
                    })
                } else {
                    Some(clone_prompt(ctx, self.launch.clone()))
                }
            }
            Page::LocalRequired if key == 'n' => Some(clone_prompt(ctx, self.launch.clone())),
            _ => None,
        };
        if let Some(action) = action {
            zeroize::Zeroize::zeroize(&mut self.fields);
            self.prompt = Some(action);
        }
    }

    fn next_projects_page(&mut self) {
        let (View::Projects(session, _), Some(page)) = (&self.view, self.next_project_page) else {
            return;
        };
        let session = session.clone();
        self.problem.clear();
        self.work(move || {
            let page = session.client.projects_page(page).map_err(err)?;
            Ok(Event::Projects {
                session,
                page,
                append: true,
            })
        });
    }

    fn picker_key(&mut self, key: KeyCode) -> Exit {
        match key {
            KeyCode::Esc
                if matches!(self.view, View::Projects(..)) && !self.profiles.is_empty() =>
            {
                self.show_profiles();
            }
            KeyCode::F(2) if matches!(self.view, View::Projects(..) | View::CheckoutProjects) => {
                self.show_profiles();
            }
            KeyCode::Esc => return Exit::Picker,
            KeyCode::Enter if self.busy.is_none() => self.open_selected(),
            KeyCode::F(3) if self.busy.is_none() => self.next_projects_page(),
            KeyCode::Down | KeyCode::Up => self.move_list(key == KeyCode::Down),
            KeyCode::Backspace => {
                self.filter.pop();
                self.clear_selection();
            }
            KeyCode::Char(c) if !c.is_control() => {
                self.filter.push(c);
                self.clear_selection();
            }
            _ => {}
        }
        Exit::Stay
    }

    fn show_profiles(&mut self) {
        self.busy = None;
        self.view = View::Profiles;
        self.filter.clear();
        self.problem.clear();
        self.clear_selection();
        if self.profiles.is_empty() {
            self.load_profiles();
        }
    }

    fn move_list(&mut self, forward: bool) {
        let count = self.matches().len();
        if count == 0 {
            return;
        }
        let i = self.list.selected().unwrap_or(0);
        let next = if forward {
            (i + 1).min(count - 1)
        } else {
            i.saturating_sub(1)
        };
        if i != next {
            self.list.select(Some(next));
            self.clear_detail();
            self.load_detail();
        }
    }

    pub(super) fn key(&mut self, key: KeyCode) -> Exit {
        if self.picking() {
            return self.picker_key(key);
        }
        if let Some(forward) = self.tab_direction(key) {
            self.switch_tab(forward);
            return Exit::Stay;
        }
        if self.busy.is_some() {
            return if self.write_pending {
                Exit::Stay
            } else {
                match key {
                    KeyCode::Esc if self.focus => {
                        self.focus = false;
                        Exit::Stay
                    }
                    KeyCode::Char(':') => Exit::Command,
                    KeyCode::Char('q') => return Exit::Quit,
                    KeyCode::Esc if !self.local_reviews => Exit::Picker,
                    _ => Exit::Stay,
                }
            };
        }
        if self.help {
            if matches!(key, KeyCode::Esc | KeyCode::Char('?')) {
                self.help = false;
            }
            return Exit::Stay;
        }
        if self.prompt.is_some() {
            match key {
                KeyCode::Esc => {
                    zeroize::Zeroize::zeroize(&mut self.fields);
                    self.prompt = None;
                }
                KeyCode::Enter => {
                    let prompt = self.prompt.take().unwrap();
                    if !prompt.input || !self.fields.trim().is_empty() {
                        let fields = std::mem::take(&mut self.fields);
                        self.problem.clear();
                        self.write_pending = true;
                        self.work(move || (prompt.run)(fields));
                    } else {
                        self.prompt = Some(prompt);
                    }
                }
                KeyCode::Backspace => {
                    self.fields.pop();
                }
                KeyCode::Char(c) if !c.is_control() => self.fields.push(c),
                _ => {}
            }
            return Exit::Stay;
        }
        if self.editing_filter.is_some() {
            match key {
                KeyCode::Esc => {
                    self.filter = self.editing_filter.take().unwrap();
                }
                KeyCode::Enter => self.editing_filter = None,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) if !c.is_control() => self.filter.push(c),
                _ => return Exit::Stay,
            }
            self.clear_selection();
            if self.editing_filter.is_none() {
                self.load_detail();
            }
            return Exit::Stay;
        }
        match key {
            KeyCode::Char('q') => return Exit::Quit,
            KeyCode::Char(':') => return Exit::Command,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('/') => self.editing_filter = Some(self.filter.clone()),
            KeyCode::Esc if self.focus => self.focus = false,
            KeyCode::Esc if !self.local_reviews => return Exit::Picker,
            KeyCode::Enter => self.open_selected(),
            KeyCode::Right | KeyCode::Char('l') => self.scroll.1 = self.scroll.1.saturating_add(1),
            KeyCode::Left | KeyCode::Char('h') => self.scroll.1 = self.scroll.1.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j')
                if self.focus
                    && let Some(rows) = &self.branch_graph =>
            {
                if usize::from(self.scroll.0) + 1 < rows.len() {
                    self.scroll.0 = self.scroll.0.saturating_add(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') if self.focus => {
                self.scroll.0 = self.scroll.0.saturating_add(1)
            }
            KeyCode::Up | KeyCode::Char('k') if self.focus => {
                self.scroll.0 = self.scroll.0.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_list(true),
            KeyCode::Up | KeyCode::Char('k') => self.move_list(false),
            KeyCode::Char(key @ ('[' | ']'))
                if self.tab == Tab::Commits && self.focus && self.show_diff =>
            {
                if let Some(patch) = &self.patch {
                    jump_hunk(patch, self.layout, &mut self.scroll.0, key == ']');
                }
            }
            KeyCode::Char(key @ ('[' | ']' | '{' | '}'))
                if self.tab != Tab::Branches
                    && (matches!(key, '[' | ']') || self.tab == Tab::Commits) =>
            {
                let last = self
                    .detail
                    .as_ref()
                    .map_or(0, |detail| detail.files.len().saturating_sub(1));
                self.select_file(if matches!(key, ']' | '}') {
                    (self.file + 1).min(last)
                } else {
                    self.file.saturating_sub(1)
                });
            }
            KeyCode::Tab if self.tab != Tab::Branches => {
                self.show_diff = !self.show_diff;
                self.scroll = (0, 0);
            }
            KeyCode::Char('r') if matches!(self.view, View::LocalReviews) => self.connect_reviews(),
            KeyCode::Char('r') => {
                self.problem.clear();
                self.load_page();
            }
            KeyCode::Char(c) => self.mutation(c),
            _ => {}
        }
        Exit::Stay
    }

    pub(super) fn draw_picker(&mut self, frame: &mut Frame) {
        let (title, empty, hint) = match &self.view {
            View::CheckoutProjects => (
                " Open project on current host ".into(),
                "No projects on this host",
                "F2 Hosts · Esc Local projects",
            ),
            View::Profiles => (
                " Choose host ".into(),
                "No configured hosts",
                "↑/↓ or Ctrl-P/N · Enter Browse · Esc Back",
            ),
            View::Projects(session, _) => (
                format!(" Open project · {} ", clean(&session.host)),
                "No projects on this host",
                "↑/↓ or Ctrl-P/N · Enter Open · F3 More · F2 Hosts · Esc Back",
            ),
            _ => return,
        };
        let [input, results, footer] = picker_popup(frame, title);
        frame.render_widget(
            Paragraph::new(format!("Fuzzy find > {}", self.filter)),
            input,
        );
        let rows = self
            .matches()
            .into_iter()
            .map(|(_, name)| clean(&name))
            .collect::<Vec<_>>();
        if rows.is_empty() {
            let message = if self.busy.is_some() {
                "Loading…"
            } else if !self.filter.is_empty() {
                "No matches in loaded results"
            } else if !self.problem.is_empty() {
                "Unavailable"
            } else {
                empty
            };
            frame.render_widget(Paragraph::new(message), results);
        } else {
            frame.render_stateful_widget(
                List::new(rows)
                    .highlight_symbol("› ")
                    .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                results,
                &mut self.list,
            );
        }
        let detail = if self.busy.is_some() {
            "Waiting for provider…"
        } else {
            &self.problem
        };
        frame.render_widget(Paragraph::new(format!("{detail}\n{hint}")), footer);
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, local_title: Option<Line<'_>>) {
        let [heading, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(body);
        let (title, list_title) = match &self.view {
            View::LocalReviews => (local_title.unwrap_or_default(), " MR/PR "),
            View::Profiles | View::CheckoutProjects | View::Projects(..) => return,
            View::Project(ctx, _) => {
                let title = local_title.unwrap_or_else(|| {
                    let mut title = Line::from(
                        self.tabs()
                            .iter()
                            .flat_map(|&tab| {
                                header_tab(tab.name(ctx.session.kind), tab == self.tab)
                            })
                            .collect::<Vec<_>>(),
                    );
                    title.push_span(format!(
                        " · {} · {} ",
                        clean(&ctx.project.path),
                        clean(&ctx.session.actor.login)
                    ));
                    title
                });
                (title, self.tab.name(ctx.session.kind))
            }
        };
        frame.render_widget(
            Paragraph::new(title).style(Style::new().add_modifier(Modifier::BOLD)),
            heading,
        );
        let rows: Vec<_> = self
            .matches()
            .into_iter()
            .map(|(_, name)| clean(&name))
            .collect();
        let list = super::theme::bordered().title(list_title);
        if rows.is_empty() {
            let message = if self.busy.is_some() {
                "Loading…"
            } else if !self.filter.is_empty() {
                "No matches in loaded results"
            } else if !self.problem.is_empty() {
                "Unavailable"
            } else if self.tab == Tab::Reviews {
                "No review requests"
            } else {
                "No entries"
            };
            frame.render_widget(Paragraph::new(message).block(list), left);
        } else {
            frame.render_stateful_widget(
                List::new(rows)
                    .block(list)
                    .highlight_symbol("› ")
                    .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                left,
                &mut self.list,
            );
        }
        let preview = super::theme::bordered().title(match (self.tab, self.focus) {
            (Tab::Branches, true) => " › Commit graph ",
            (Tab::Branches, false) => " Commit graph ",
            (_, true) => " › Preview ",
            (_, false) => " Preview ",
        });
        let inner = preview.inner(right);
        frame.render_widget(preview, right);
        match (&self.view, &self.detail) {
            (View::LocalReviews, _) => {
                let message = if self.busy.is_some() { "Connecting to the project remote…" } else { &self.problem };
                frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: false }), inner);
            }
            (View::Project(_, None), _) if !self.problem.is_empty() => {
                frame.render_widget(Paragraph::new(self.problem.as_str()).wrap(Wrap { trim: false }), inner);
            }
            (View::Project(_, Some(Page::Settings(settings))), None) if !settings.unavailable.is_empty() => {
                frame.render_widget(Paragraph::new(format!("Unavailable: {}", settings.unavailable.join(", "))), inner);
            }
            (View::Project(_, Some(Page::LocalRequired)), _) => frame.render_widget(Paragraph::new("This tab requires a local checkout. Press n to choose a clone destination, or o to return to your existing local checkout." ).wrap(Wrap { trim: false }), inner),
            (View::Project(_, Some(Page::Branches(_))), _) => {
                if let Some(rows) = &self.branch_graph {
                    draw_graph(frame, inner, rows, usize::from(self.scroll.0), self.focus, self.scroll.1);
                } else {
                    let message = if self.busy.is_some() {
                        "Loading commit graph…"
                    } else if !self.problem.is_empty() {
                        &self.problem
                    } else {
                        "No branch selected"
                    };
                    frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: false }), inner);
                }
            }
            (_, Some(detail)) if self.show_diff && !detail.files.is_empty() => {
                let [title, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
                let file = &detail.files[self.file];
                let old = file.old_path.as_ref().map(|path| format!(" ← {}", clean(path))).unwrap_or_default();
                frame.render_widget(Paragraph::new(format!("File {}/{} · {}{old} · Tab description", self.file + 1, detail.files.len(), clean(&file.path))), title);
                if let Some(patch) = &self.patch {
                    draw_patch(frame, body, patch, if self.tab == Tab::Reviews { DiffLayout::SideBySide } else { self.layout }, self.scroll);
                    if self.tab == Tab::Commits && self.focus {
                        highlight_hunk(frame, body, patch, self.layout, self.scroll.0);
                    }
                } else { frame.render_widget(Paragraph::new("Patch unavailable from provider"), body); }
            }
            (_, Some(detail)) => frame.render_widget(Paragraph::new(clean_lines(&detail.text)).wrap(Wrap { trim: false }).scroll(self.scroll), inner),
            _ => frame.render_widget(Paragraph::new(if self.busy.is_some() { "Loading preview…" } else { "No preview" }), inner),
        }
        let footer_text = if self.editing_filter.is_some() {
            format!(" /{} (loaded results)", self.filter)
        } else if !self.problem.is_empty() {
            self.problem.clone()
        } else if self.busy.is_some() {
            " Waiting for provider…   h/l Tabs   : Commands".into()
        } else if self.tab == Tab::Commits && self.focus && self.show_diff {
            " j/k Scroll   [/] Hunk   {/} File   Tab Commit details   Esc Commits   ? Help".into()
        } else if self.tab == Tab::Branches && self.focus {
            " j/k Select commit   h/l Scroll horizontally   Esc Branches   ? Help".into()
        } else {
            " j/k Move  h/l Tabs  Enter Focus  F4 Settings  / Filter loaded  r Refresh  ? Help  : Commands"
                .into()
        };
        frame.render_widget(Paragraph::new(footer_text), footer);
        if self.help {
            let keys = match self.tab {
                Tab::Reviews => {
                    "c Comment · I Inline comment · R Resolve/reopen thread\na Approve · m Merge · w Local worktree\n+ Add assignee · - Remove assignee\n[/] Change file · Tab Description/comments"
                }
                Tab::Issues => "n New issue · c Comment · x Close issue",
                Tab::Settings => {
                    "n Create variable · N Set secret/masked variable\ne Replace variable · d Delete selected value\nf Toggle force push · g Toggle required signatures"
                }
                Tab::Branches => {
                    "n Open review from selected branch\nP Publish the chosen local source branch (separate confirmation)"
                }
                Tab::Status | Tab::Stash => "n Clone · o Open existing checkout",
                Tab::Commits => {
                    "[/] Change file (hunk in focused diff) · {/} Change file · Tab Commit details"
                }
            };
            popup(
                frame,
                " Hosted keybindings ",
                format!(
                    "{keys}\n\nj/k Move · h/l Tabs or horizontal scroll\nEnter Focus · Esc Back · / Filter · : Commands · F4 Settings"
                ),
            );
        }
        if let Some(prompt) = &self.prompt {
            popup(
                frame,
                " Confirm operation ",
                if prompt.input {
                    let visible = if prompt.hidden {
                        "•".repeat(self.fields.chars().count())
                    } else {
                        self.fields.clone()
                    };
                    format!(
                        "{}\n\n> {}\n\nEnter Confirm · Esc Cancel",
                        prompt.title, visible
                    )
                } else {
                    format!("{}\n\nEnter Confirm · Esc Cancel", prompt.title)
                },
            );
        }
    }
}

fn profiles() -> (Vec<(String, ProviderProfile)>, String) {
    let (mut profiles, warning): (Vec<_>, _) = match Config::load() {
        Ok(config) => {
            status::register_provider_env(&config);
            (config.providers.into_iter().collect(), String::new())
        }
        Err(error) => (Vec::new(), clean(&error.to_string())),
    };
    for (name, profile) in crate::provider::cli_profiles() {
        if !profiles
            .iter()
            .any(|(_, old)| old.kind == profile.kind && profile_url(old) == profile_url(&profile))
        {
            profiles.push((name, profile));
        }
    }
    (profiles, warning)
}

fn profile_url(profile: &ProviderProfile) -> Option<reqwest::Url> {
    let host = &profile.host;
    let mut url = if host.contains("://") {
        reqwest::Url::parse(host)
    } else {
        reqwest::Url::parse(&format!("https://{host}"))
    }
    .ok()?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    if profile.kind == "github" && url.host_str() == Some("api.github.com") {
        url.set_host(Some("github.com")).ok()?;
    }
    if url.path() != "/" && url.path().ends_with('/') {
        url.path_segments_mut().ok()?.pop_if_empty();
    }
    Some(url)
}

fn connect(profile: &ProviderProfile) -> Result<Session, String> {
    let kind = match profile.kind.as_str() {
        "github" => ProviderKind::GitHub,
        "gitlab" => ProviderKind::GitLab,
        _ => return Err("Provider kind must be github or gitlab".into()),
    };
    let client =
        Arc::new(ProviderClient::new(kind, &profile.host, &profile.token_env).map_err(err)?);
    let actor = client.actor().map_err(err)?;
    Ok(Session {
        client,
        actor,
        kind,
        host: profile.host.clone(),
    })
}

fn checkout_profile(root: &Path) -> Result<ProviderProfile, String> {
    let (profiles, targets) = remote_targets(root)?;
    let Some(&(index, _)) = targets.first() else {
        return Err("No remote matches a configured host. F2 chooses a host.".into());
    };
    if !targets.iter().all(|(other, _)| *other == index) {
        return Err("Multiple hosts or profiles match. F2 chooses a host.".into());
    }
    Ok(profiles[index].1.clone())
}

type RemoteTargets = (Vec<(String, ProviderProfile)>, Vec<(usize, String)>);

fn review_target(root: &Path) -> Result<(ProviderProfile, String), String> {
    let (profiles, targets) = remote_targets(root)?;
    match targets.as_slice() {
        [(index, path)] => Ok((profiles[*index].1.clone(), path.clone())),
        [] => Err(
            "No Git remote matches a configured host. Use :host to browse hosted projects.".into(),
        ),
        _ => Err(
            "Multiple remotes or profiles match. Use :host to choose the hosted project.".into(),
        ),
    }
}

fn remote_targets(root: &Path) -> Result<RemoteTargets, String> {
    let remotes = crate::index::checked(status::git(root).args(["remote", "-v"]))
        .map_err(|_| "Could not read Git remotes")?;
    if remotes.is_empty() {
        return Err("No Git remote is configured for this checkout.".into());
    }
    let (profiles, _) = profiles();
    let mut targets = Vec::new();
    for line in String::from_utf8_lossy(&remotes).lines() {
        let Some(raw) = line
            .split_once('\t')
            .and_then(|(_, value)| value.strip_suffix(" (fetch)"))
        else {
            continue;
        };
        let url = if raw.contains("://") {
            reqwest::Url::parse(raw)
        } else {
            let Some((host, path)) = raw.split_once(':').filter(|(host, _)| !host.contains('/'))
            else {
                continue;
            };
            reqwest::Url::parse(&format!("ssh://{host}/{}", path.trim_start_matches('/')))
        };
        let Ok(url) = url else { continue };
        if !matches!(url.scheme(), "https" | "http" | "ssh" | "git") {
            continue;
        }
        for (index, (_, profile)) in profiles.iter().enumerate() {
            let Some(base) = profile_url(profile) else {
                continue;
            };
            if base.host_str() != url.host_str()
                || matches!(url.scheme(), "http" | "https") && base.port() != url.port()
            {
                continue;
            }
            let Some(path) = url
                .path()
                .strip_prefix(base.path().trim_end_matches('/'))
                .and_then(|path| path.strip_prefix('/'))
            else {
                continue;
            };
            let path = path.trim_end_matches('/');
            let path = path.strip_suffix(".git").unwrap_or(path);
            if !path.contains('/')
                || path
                    .split('/')
                    .any(|part| part.is_empty() || matches!(part, "." | ".."))
            {
                continue;
            }
            if !targets
                .iter()
                .any(|(old_index, old_path)| *old_index == index && old_path == path)
            {
                targets.push((index, path.to_owned()));
            }
        }
    }
    Ok((profiles, targets))
}

fn issue_action(ctx: Context, key: char, issue: Option<&Issue>) -> Option<Prompt> {
    let number = issue.map(|issue| issue.number);
    let (title, input) = match (key, number) {
        ('n', _) => ("Create issue · enter title | description".into(), true),
        ('c', Some(number)) => (format!("Comment on issue #{number}"), true),
        ('x', Some(number)) => (format!("Close issue #{number}"), false),
        _ => return None,
    };
    Some(prompt(ctx.clone(), title, input, move |fields| {
        let action = match key {
            'n' => {
                let (title, description) = fields.split_once('|').unwrap_or((&fields, ""));
                IssueAction::Create {
                    title: title.trim(),
                    description: description.trim(),
                }
            }
            'c' => IssueAction::Comment {
                number: number.unwrap(),
                body: &fields,
            },
            _ => IssueAction::Close {
                number: number.unwrap(),
            },
        };
        ctx.session
            .client
            .mutate_issue(&ctx.project, action)
            .map(Event::Applied)
            .map_err(err)
    }))
}

fn review_action(ctx: Context, key: char, review: Option<&Review>) -> Option<Prompt> {
    let item = review?;
    let number = item.number;
    let head = item.head_sha.clone();
    let destination = item.target_branch.clone();
    let (title, input) = match key {
        'a' => (format!("Approve #{number} at {head}"), false),
        'm' => (
            format!(
                "Merge #{number} at {} into {}\nThe provider cannot atomically guard destination changes.",
                short(&head),
                clean(&destination)
            ),
            false,
        ),
        'c' => (format!("Post comment on review #{number}"), true),
        '+' => (
            format!("Add assignee to #{number} · enter actor number | login"),
            true,
        ),
        '-' => (
            format!("Remove assignee from #{number} · enter actor number | login"),
            true,
        ),
        'R' => (
            format!(
                "Resolve or reopen a discussion on #{number} · enter thread identifier | resolve or reopen"
            ),
            true,
        ),
        _ => return None,
    };
    Some(prompt(ctx.clone(), title, input, move |fields| {
        let client = &ctx.session.client;
        let review = client.review(&ctx.project, number).map_err(err)?;
        if key == 'R' {
            let (thread, state) = fields
                .split_once('|')
                .ok_or("Enter thread identifier | resolve or reopen")?;
            let resolved = match state.trim() {
                "resolve" => true,
                "reopen" => false,
                _ => return Err("Enter resolve or reopen".into()),
            };
            return client
                .mutate_review(
                    &ctx.project,
                    ReviewAction::ResolveThread {
                        number,
                        thread: thread.trim(),
                        resolved,
                    },
                )
                .map(Event::Applied)
                .map_err(err);
        }
        if matches!(key, 'a' | 'm')
            && (review.head_sha != head || review.target_branch != destination)
        {
            return Err("Review revision or destination changed; refresh and confirm again".into());
        }
        let actor = if matches!(key, '+' | '-') {
            let (id, login) = fields.split_once('|').ok_or("Enter actor number | login")?;
            Some(Actor {
                id: id.trim().parse().map_err(|_| "Invalid actor number")?,
                login: login.trim().into(),
            })
        } else {
            None
        };
        let action = match key {
            'a' => ReviewAction::Approve { review: &review },
            'm' => ReviewAction::Merge { review: &review },
            'c' => ReviewAction::Comment {
                number,
                body: &fields,
            },
            '+' => ReviewAction::AddAssignee {
                number,
                actor: actor.as_ref().unwrap(),
            },
            _ => ReviewAction::RemoveAssignee {
                number,
                actor: actor.as_ref().unwrap(),
            },
        };
        client
            .mutate_review(&ctx.project, action)
            .map(Event::Applied)
            .map_err(err)
    }))
}

fn create_review(ctx: Context, branch: &HostedBranch, local: Option<PathBuf>) -> Prompt {
    let (source_branch, sha) = (branch.name.clone(), branch.sha.clone());
    prompt(
        ctx.clone(),
        format!(
            "Open review from {} at {}\nEnter target branch | title | description",
            clean(&source_branch),
            short(&sha)
        ),
        true,
        move |fields| {
            if let Some(root) = local {
                require_matching_checkout(&root, &ctx.project)?;
            }
            let mut parts = fields.splitn(3, '|').map(str::trim);
            let target_branch = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or("Enter a target branch")?;
            let title = parts
                .next()
                .filter(|value| !value.is_empty())
                .ok_or("Enter a title")?;
            let description = parts.next().unwrap_or_default();
            ctx.session
                .client
                .mutate_review(
                    &ctx.project,
                    ReviewAction::Create {
                        source_branch: &source_branch,
                        target_branch,
                        head_sha: &sha,
                        title,
                        description,
                    },
                )
                .map(Event::Applied)
                .map_err(err)
        },
    )
}

fn publish_branch(ctx: Context, source: &HostedBranch, root: PathBuf) -> Prompt {
    let reference = format!("refs/heads/{}", source.name);
    let sha = source.sha.clone();
    let title = format!(
        "Push {} → {} at {} without force\nThis does not create a review.",
        clean(&reference),
        clean(&ctx.project.path),
        short(&sha)
    );
    prompt(ctx.clone(), title, false, move |_| {
        require_matching_checkout(&root, &ctx.project)?;
        let current =
            crate::index::checked(status::git(&root).args(["rev-parse", "--verify", &reference]))
                .map_err(err)?;
        if current.strip_suffix(b"\n") != Some(sha.as_bytes()) {
            return Err("Local branch tip changed; reopen review creation from Branches".into());
        }
        let url = clone_url(&ctx.project)?;
        let refspec = format!("{sha}:{reference}");
        crate::index::checked(
            status::git(&root)
                .args([
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.https.allow=always",
                    "-c",
                    "http.followRedirects=false",
                    "push",
                    "--porcelain",
                    "--",
                ])
                .arg(url.as_str())
                .arg(refspec)
                .env("GIT_TERMINAL_PROMPT", "0"),
        )
        .map_err(|_| {
            "Git did not confirm the push; refresh the hosted branch before retrying".to_owned()
        })?;
        Ok(Event::Applied(Mutation::Applied))
    })
}

fn settings_action(
    ctx: Context,
    key: char,
    settings: &Settings,
    selected: Option<usize>,
) -> Option<Prompt> {
    let selection = selected
        .and_then(|i| i.checked_sub(settings.protections.len()))
        .and_then(|i| settings.variables.get(i));
    let rule = selected.and_then(|i| settings.protections.get(i));
    let (title, input) = match key {
        'n' => (
            "Create non-secret variable · enter key | value".into(),
            true,
        ),
        'e' if !selection?.secret || matches!(ctx.session.kind, ProviderKind::GitLab) => (
            format!("Replace variable {} · enter value", clean(&selection?.key)),
            true,
        ),
        'd' => (
            format!(
                "Delete {} {}",
                if selection?.secret {
                    "secret or masked variable"
                } else {
                    "variable"
                },
                clean(&selection?.key)
            ),
            false,
        ),
        'N' if matches!(ctx.session.kind, ProviderKind::GitHub) => (
            "Create or replace write-only secret · enter key|value (input hidden)".into(),
            true,
        ),
        'N' => (
            "Create masked variable · enter key | value (input hidden)".into(),
            true,
        ),
        'f' if matches!(ctx.session.kind, ProviderKind::GitLab) && !rule?.inherited => (
            format!(
                "Change force-push permission on {}: {} → {}",
                clean(&rule?.name),
                rule?.allow_force_push?,
                !rule?.allow_force_push?
            ),
            false,
        ),
        'g' if !rule?.inherited => (
            format!(
                "Change required signatures on {}: {} → {}",
                clean(&rule?.name),
                rule?.required_signatures?,
                !rule?.required_signatures?
            ),
            false,
        ),
        _ => return None,
    };
    let variable = selection.map(|v| (v.key.clone(), v.scope.clone(), v.secret));
    let rule = rule.and_then(|r| {
        Some((
            r.name.clone(),
            if key == 'g' {
                r.required_signatures?
            } else {
                r.allow_force_push?
            },
        ))
    });
    let mut request = prompt(ctx.clone(), title, input, move |fields| {
        let fields = zeroize::Zeroizing::new(fields);
        if key == 'N' {
            let (key, value) = fields.split_once('|').ok_or("Enter key | value")?;
            let client = &ctx.session.client;
            if matches!(ctx.session.kind, ProviderKind::GitHub) {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let key_data = client.github_secret_public_key(&ctx.project).map_err(err)?;
                let decoded = STANDARD
                    .decode(key_data.key)
                    .map_err(|_| "Invalid repository public key")?;
                let public_key = crypto_box::PublicKey::from_slice(&decoded)
                    .map_err(|_| "Invalid repository public key")?;
                let sealed = public_key
                    .seal(&mut crypto_box::aead::OsRng, value.as_bytes())
                    .map_err(|_| "Unable to encrypt secret")?;
                let encrypted_value = STANDARD.encode(sealed);
                return client
                    .update_settings(
                        &ctx.project,
                        ProjectSetting::PutEncryptedSecret {
                            key: key.trim(),
                            key_id: &key_data.key_id,
                            encrypted_value: &encrypted_value,
                        },
                    )
                    .map(Event::Applied)
                    .map_err(err);
            }
            return client
                .update_settings(
                    &ctx.project,
                    ProjectSetting::CreateMaskedVariable {
                        key: key.trim(),
                        scope: None,
                        value,
                    },
                )
                .map(Event::Applied)
                .map_err(err);
        }
        let action = match key {
            'n' => {
                let (key, value) = fields.split_once('|').ok_or("Enter key | value")?;
                ProjectSetting::CreateVariable {
                    key: key.trim(),
                    value: value.trim(),
                    scope: None,
                }
            }
            'e' => {
                let (key, scope, _) = variable.as_ref().unwrap();
                ProjectSetting::ReplaceVariable {
                    key,
                    scope: scope.as_deref(),
                    value: &fields,
                }
            }
            'd' => {
                let (key, scope, secret) = variable.as_ref().unwrap();
                if *secret && matches!(ctx.session.kind, ProviderKind::GitHub) {
                    ProjectSetting::DeleteSecret { key }
                } else {
                    ProjectSetting::DeleteVariable {
                        key,
                        scope: scope.as_deref(),
                    }
                }
            }
            'g' => {
                let (branch, before) = rule.as_ref().unwrap();
                ProjectSetting::RequireSignatures {
                    branch,
                    before: *before,
                    after: !before,
                }
            }
            _ => {
                let (branch, before) = rule.as_ref().unwrap();
                ProjectSetting::AllowForcePush {
                    branch,
                    before: *before,
                    after: !before,
                }
            }
        };
        ctx.session
            .client
            .update_settings(&ctx.project, action)
            .map(Event::Applied)
            .map_err(err)
    });
    request.hidden = key == 'N' || key == 'e' && selection.is_some_and(|value| value.secret);
    Some(request)
}

fn prompt(
    ctx: Context,
    title: String,
    input: bool,
    run: impl FnOnce(String) -> Result<Event, String> + Send + 'static,
) -> Prompt {
    let title = format!(
        "{} as {}\n{title}",
        clean(&ctx.project.path),
        clean(&ctx.session.actor.login)
    );
    let session = ctx.session.clone();
    let run = Box::new(move |input| {
        let actor = session.client.actor().map_err(err)?;
        if actor.id != session.actor.id {
            return Err("Authenticated actor changed; reconnect the profile".into());
        }
        run(input)
    });
    Prompt {
        title,
        input,
        hidden: false,
        run,
    }
}

fn inline_prompt(ctx: Context, review: &Review, file: &HostedFile) -> Option<Prompt> {
    let shown = file.patch.clone()?;
    let review = review.clone();
    let new_path = file.path.clone();
    let old_path = file.old_path.clone().unwrap_or_else(|| new_path.clone());
    let patch = diff::parse(shown.as_bytes());
    let title = format!(
        "Inline comment on #{} at {} · {}\nEnter old or new | line number | comment\nGitHub cannot atomically guard the diff base.",
        review.number,
        short(&review.head_sha),
        clean(&new_path)
    );
    Some(prompt(ctx.clone(), title, true, move |input| {
        let mut fields = input.splitn(3, '|').map(str::trim);
        let old_side = match fields.next() {
            Some("old") => true,
            Some("new") => false,
            _ => return Err("Choose old or new side".into()),
        };
        let number = fields
            .next()
            .and_then(|field| field.parse::<u64>().ok())
            .ok_or("Enter a positive line number")?;
        let body = fields
            .next()
            .filter(|text| !text.is_empty())
            .ok_or("Enter a comment")?;
        let anchor = patch.split.iter().any(|(left, right)| {
            let row = if old_side { left } else { right };
            row.split_whitespace()
                .next()
                .and_then(|part| part.parse::<u64>().ok())
                == Some(number)
        });
        if !anchor {
            return Err("Line is not present on the selected diff side".into());
        }
        let client = &ctx.session.client;
        let current = client.review(&ctx.project, review.number).map_err(err)?;
        if current.head_sha != review.head_sha || current.base_sha != review.base_sha {
            return Err("Review changed; refresh and reselect the anchor".into());
        }
        let files = client.review_files(&ctx.project, &current).map_err(err)?;
        if !files.iter().any(|candidate| {
            candidate.path == new_path && candidate.patch.as_deref() == Some(&shown)
        }) {
            return Err("Displayed patch changed; refresh and reselect the anchor".into());
        }
        let anchor = crate::provider::InlineAnchor {
            old_path: &old_path,
            new_path: &new_path,
            old_side,
            line: number,
        };
        client
            .mutate_review(
                &ctx.project,
                ReviewAction::InlineComment {
                    review: &review,
                    anchor,
                    body,
                },
            )
            .map(Event::Applied)
            .map_err(err)
    }))
}

fn require_matching_checkout(root: &Path, project: &Project) -> Result<(), String> {
    let expected = reqwest::Url::parse(&project.clone_url).map_err(err)?;
    let remotes = crate::index::checked(status::git(root).args(["remote", "-v"])).map_err(err)?;
    let expected_host = expected.host_str().ok_or("Invalid clone origin")?;
    let expected_path = expected.path().trim_matches('/').trim_end_matches(".git");
    let matches = String::from_utf8_lossy(&remotes)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .any(|url| {
            if let Ok(url) = reqwest::Url::parse(url) {
                url.host_str() == Some(expected_host)
                    && url.path().trim_matches('/').trim_end_matches(".git") == expected_path
            } else if let Some((host, path)) = url.split_once(':') {
                host.rsplit('@').next() == Some(expected_host)
                    && path.trim_matches('/').trim_end_matches(".git") == expected_path
            } else {
                false
            }
        });
    if matches {
        Ok(())
    } else {
        Err("No matching remote in the selected checkout; clone this project first".into())
    }
}

fn worktree_prompt(ctx: Context, review: &Review, root: PathBuf) -> Prompt {
    let number = review.number;
    let head = review.head_sha.clone();
    let title = format!(
        "Open review #{number} ({}) in a detached worktree · enter a new destination",
        short(&head)
    );
    prompt(ctx.clone(), title, true, move |path| {
        require_matching_checkout(&root, &ctx.project)?;
        let url = clone_url(&ctx.project)?;
        let reference = match ctx.session.kind {
            ProviderKind::GitHub => format!("refs/pull/{number}/head"),
            ProviderKind::GitLab => format!("refs/merge-requests/{number}/head"),
        };
        let dest = root.join(path);
        if dest.exists() {
            return Err("Worktree destination already exists".into());
        }
        let unique = tempfile::Builder::new()
            .prefix("sindri-review-")
            .tempdir_in(&root)
            .map_err(err)?;
        let name = unique
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Unable to allocate Git reference")?;
        let temporary = format!("refs/sindri/{name}");
        let refspec = format!("{reference}:{temporary}");
        crate::index::checked(
            status::git(&root)
                .args([
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.https.allow=always",
                    "-c",
                    "http.followRedirects=false",
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--",
                ])
                .arg(url.as_str())
                .arg(&refspec)
                .env("GIT_TERMINAL_PROMPT", "0"),
        )
        .map_err(err)?;
        let result = (|| {
            let fetched = crate::index::checked(status::git(&root).args([
                "rev-parse",
                "--verify",
                &temporary,
            ]))
            .map_err(err)?;
            let fetched_oid = std::str::from_utf8(&fetched).map_err(err)?.trim_end();
            let delete = || {
                crate::index::checked(status::git(&root).args([
                    "update-ref",
                    "-d",
                    &temporary,
                    fetched_oid,
                ]))
                .map_err(err)
            };
            if fetched_oid != head {
                delete()?;
                return Err("Review ref moved; refresh and confirm again".into());
            }
            let checkout = crate::index::checked(
                status::git(&root)
                    .args(["worktree", "add", "--detach", "--"])
                    .arg(&dest)
                    .arg(&head),
            )
            .map_err(err);
            delete()?;
            checkout?;
            Ok(Event::OpenLocal(dest))
        })();
        result
    })
}

fn clone_url(project: &Project) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(&project.clone_url).map_err(err)?;
    let web = reqwest::Url::parse(&project.web_url).map_err(err)?;
    if url.scheme() != "https"
        || url.origin() != web.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Provider did not return a plain HTTPS clone URL on the project origin".into());
    }
    Ok(url)
}

fn clone_prompt(ctx: Context, launch: PathBuf) -> Prompt {
    let title = format!(
        "Clone {} · enter a new local directory",
        clean(&ctx.project.path)
    );
    Prompt {
        title,
        input: true,
        hidden: false,
        run: Box::new(move |path| {
            let url = clone_url(&ctx.project)?;
            let dest = launch.join(Path::new(&path));
            if dest.exists() {
                return Err("Clone destination already exists".into());
            }
            crate::index::checked(
                status::git(&launch)
                    .args([
                        "-c",
                        "protocol.allow=never",
                        "-c",
                        "protocol.https.allow=always",
                        "-c",
                        "http.followRedirects=false",
                        "clone",
                        "--",
                    ])
                    .arg(url.as_str())
                    .arg(&dest)
                    .env("GIT_TERMINAL_PROMPT", "0"),
            )
            .map_err(err)?;
            Ok(Event::OpenLocal(dest))
        }),
    }
}

fn comment_text(comments: Vec<crate::provider::Comment>) -> String {
    comments
        .into_iter()
        .map(|comment| {
            let location = comment
                .path
                .map(|path| format!(" · {path}:{}", comment.line.unwrap_or(0)))
                .unwrap_or_default();
            let thread = comment
                .thread
                .map(|id| format!(" · thread {id} [{}]", yes_no(comment.resolved)))
                .unwrap_or_default();
            format!("{}{}{}\n{}", comment.author, location, thread, comment.body)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "Yes",
        Some(false) => "No",
        None => "Unavailable",
    }
}
fn clean(text: &str) -> String {
    status::display(text.as_bytes())
}
fn clean_lines(text: &str) -> String {
    text.lines().map(clean).collect::<Vec<_>>().join("\n")
}
fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}
fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod popup_tests {
    use super::*;
    use crate::app::{App, Mode, local_project};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn host_search_overlays_checkout_until_project_is_selected() {
        let root = PathBuf::from("/checkout");
        let layout = DiffLayout::default();
        let mut app = App::new(root.clone(), layout);
        app.status = Some(status::Status {
            root: root.clone(),
            branch: "main".into(),
            entries: Vec::new(),
        });
        app.mode = Mode::Picker;
        app.projects.push(local_project(root.clone(), true));
        app.project_list.select(Some(0));

        let mut picker = Hosted::new_view(root.clone(), Some(root), layout, View::Profiles);
        picker.profiles.push((
            "gh · github.example".into(),
            ProviderProfile {
                kind: "github".into(),
                host: "github.example".into(),
                token_env: String::new(),
            },
        ));
        app.hosted = Some(picker);

        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        let mut draw = |app: &mut App| {
            terminal.draw(|frame| app.draw(frame)).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(120)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        for c in "ghex".chars() {
            app.key(KeyCode::Char(c));
        }
        let hosts = draw(&mut app);
        assert!(hosts[0].contains("[Status]") && hosts[0].contains("/checkout"));
        assert!(hosts.iter().any(|row| row.contains("Choose host")));
        assert!(hosts.iter().any(|row| row.contains("Fuzzy find > ghex")));
        assert!(hosts.iter().any(|row| row.contains("gh · github.example")));

        app.key(KeyCode::Esc);
        assert!(
            draw(&mut app)
                .iter()
                .any(|row| row.contains("Open project"))
        );
        app.key(KeyCode::Enter);
        let checkout = draw(&mut app);
        assert_eq!(checkout[0], hosts[0]);
        assert!(!checkout.iter().any(|row| row.contains("Fuzzy find")));

        let (client, project) = crate::provider::popup_fixture();
        let session = Session {
            client: Arc::new(client),
            actor: Actor {
                id: 1,
                login: "demo".into(),
            },
            kind: ProviderKind::GitHub,
            host: "github.example".into(),
        };
        app.mode = Mode::Picker;
        let mut picker = Hosted::new_view(
            app.launch.clone(),
            None,
            layout,
            View::Projects(session, vec![project]),
        );
        picker.clear_selection();
        app.hosted = Some(picker);
        for c in "hstprj".chars() {
            app.key(KeyCode::Char(c));
        }
        let projects = draw(&mut app);
        assert_eq!(projects[0], checkout[0]);
        assert!(
            projects
                .iter()
                .any(|row| row.contains("Fuzzy find > hstprj"))
        );
        assert!(
            projects
                .iter()
                .any(|row| row.contains("› team/hosted-project"))
        );

        app.key(KeyCode::Enter);
        let hosted = draw(&mut app);
        assert!(hosted[0].contains("[Commits]") && hosted[0].contains("team/hosted-project"));
        assert!(!hosted.iter().any(|row| row.contains("Fuzzy find")));
    }

    #[test]
    fn tab_switch_discards_pending_read_but_preserves_write() {
        let (client, project) = crate::provider::popup_fixture();
        let ctx = Context {
            session: Session {
                client: Arc::new(client),
                actor: Actor {
                    id: 1,
                    login: "demo".into(),
                },
                kind: ProviderKind::GitHub,
                host: "github.example".into(),
            },
            project,
        };
        let mut hosted = Hosted::new_view(
            PathBuf::from("/checkout"),
            None,
            DiffLayout::default(),
            View::Project(ctx, None),
        );
        let (send, receive) = mpsc::channel();
        hosted.busy = Some(receive);
        hosted.write_pending = true;
        hosted.key(KeyCode::Left);
        assert!(hosted.tab == Tab::Commits);
        send.send(Err("Write result".into())).unwrap();
        hosted.update();
        assert_eq!(hosted.problem, "Write result");

        let (send, receive) = mpsc::channel();
        hosted.busy = Some(receive);
        let (settings, probe) = mpsc::channel();
        hosted.settings_probe = Some(probe);
        hosted.key(KeyCode::Char('h'));
        assert!(hosted.tab == Tab::Status);
        assert!(send.send(Err("Old tab result".into())).is_err());
        settings.send(true).unwrap();
        assert!(hosted.update().0);
        assert!(hosted.tabs().contains(&Tab::Settings));
        assert!(hosted.problem.is_empty());
    }

    #[test]
    fn hosted_branch_preview_draws_merge_lanes_and_selects_nodes() {
        let (client, project) = crate::provider::popup_fixture();
        let ctx = Context {
            session: Session {
                client: Arc::new(client),
                actor: Actor {
                    id: 1,
                    login: "demo".into(),
                },
                kind: ProviderKind::GitHub,
                host: "github.example".into(),
            },
            project,
        };
        let branches = Page::Branches(vec![HostedBranch {
            name: "main".into(),
            sha: "tip".into(),
        }]);
        let mut hosted = Hosted::new_view(
            PathBuf::from("/checkout"),
            None,
            DiffLayout::default(),
            View::Project(ctx, Some(branches)),
        );
        hosted.tab = Tab::Branches;
        hosted.clear_selection();
        let commit = |oid: &str, subject: &str, parents: &[&str]| Commit {
            oid: oid.into(),
            parents: parents.iter().map(|p| (*p).into()).collect(),
            author: String::new(),
            date: String::new(),
            subject: subject.into(),
        };
        let rows = graph_rows(&[
            commit("tip", "Merge topic", &["main", "topic"]),
            commit("topic", "Topic change", &["base"]),
            commit("main", "Main change", &["base"]),
            commit("base", "Common base", &[]),
        ]);
        let (send, receive) = mpsc::channel();
        send.send(Ok(Event::BranchGraph(rows))).unwrap();
        hosted.busy = Some(receive);
        hosted.update();

        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        let mut selected = |hosted: &mut Hosted, text: &str| {
            terminal.draw(|frame| hosted.draw(frame, None)).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(120)
                .find_map(|row| {
                    let line: String = row.iter().map(|cell| cell.symbol()).collect();
                    let x = line[..line.find(text)?].chars().count();
                    Some(row[x].modifier.contains(Modifier::REVERSED))
                })
        };
        assert_eq!(selected(&mut hosted, "● ╲ tip Merge topic"), Some(false));
        hosted.key(KeyCode::Enter);
        assert_eq!(selected(&mut hosted, "● ╲ tip Merge topic"), Some(true));
        hosted.key(KeyCode::Down);
        assert_eq!(selected(&mut hosted, "│ ● topic Topic change"), Some(true));
        assert_eq!(selected(&mut hosted, "● ╲ tip Merge topic"), Some(false));
    }
}
