use super::*;
use crate::review::provider::{Account, DiffFile, Note, Project, Request, RequestStatus};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};

fn review() -> Reviews {
    let request = Request {
        number: 7,
        identity: "request-seven".into(),
        title: "Improve review navigation".into(),
        author: "author".into(),
        created_at: "2026-10-01T07:30:00Z".into(),
        updated_at: "2026-10-02T09:00:00Z".into(),
        status: RequestStatus::Open,
        source: "topic".into(),
        target: "main".into(),
        description: "Request description".into(),
        head: "a".repeat(40),
        ..Request::default()
    };
    let notes = |author: &str, body: &str| {
        vec![Note {
            author: author.into(),
            body: body.into(),
        }]
    };
    let detail = DetailView::new(Details {
        request: request.clone().into(),
        ci: "passed".into(),
        warning: String::new(),
        threads: vec![
            Thread {
                id: "global".into(),
                notes: notes("alice", "Global body"),
                anchor: None,
                inline: false,
                resolvable: false,
                resolved: false,
                outdated: false,
            },
            Thread {
                id: "inline".into(),
                notes: notes("bob", "Inline body"),
                inline: true,
                anchor: Some(Anchor {
                    old_path: "old.rs".into(),
                    new_path: "new.rs".into(),
                    side: Side::Old,
                    line: 10,
                    other: None,
                }),
                resolvable: true,
                resolved: false,
                outdated: false,
            },
        ],
        files: vec![DiffFile {
            old_path: "old.rs".into(),
            new_path: "new.rs".into(),
            patch: "@@ -10,2 +20,2 @@\n-removed text\n+added text\n shared text".into(),
        }],
    });
    Reviews {
        project: Some(Project::fixture("team/repo").into()),
        account: Some(Account {
            id: 42,
            name: "reviewer".into(),
        }),
        detail: Some(detail),
        requests: vec![super::super::Summary {
            number: request.number,
            title: request.title,
            draft: request.draft,
        }],
        ..Reviews::default()
    }
}

fn draw(reviews: &mut Reviews, terminal: &mut Terminal<TestBackend>, stacked: bool) -> String {
    terminal
        .draw(|frame| {
            let settings = Settings {
                stacked,
                ..Settings::default()
            };
            reviews.draw(
                frame,
                Rect::new(0, 0, 26, 35),
                Rect::new(26, 0, 94, 35),
                settings,
                crate::desktop::Theme::new().palette,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..35)
        .map(|y| {
            (0..120)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(reviews: &mut Reviews, code: KeyCode) {
    reviews.key(KeyEvent::new(code, KeyModifiers::NONE), false);
}

#[test]
fn panel_search_selects_a_review_preview_line_or_pending_action_without_opening_it() {
    let mut reviews = review();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    let target = |reviews: &Reviews, query| {
        let mut matches = PanelMatches::new(query);
        reviews.panel_matches(&mut matches);
        matches.target(0)
    };
    assert_eq!(target(&reviews, "shrd txt"), None);
    assert_eq!(target(&reviews, "imprv nvg"), Some(0));
    key(&mut reviews, KeyCode::Enter);
    draw(&mut reviews, &mut terminal, false);
    reviews.jump_to_match(target(&reviews, "shrd txt").unwrap());
    assert!(reviews.focus == Focus::Preview);
    assert_eq!(
        reviews
            .detail
            .as_ref()
            .unwrap()
            .anchor(Side::Old)
            .unwrap()
            .line,
        11
    );
    assert!(!reviews.modal());

    key(&mut reviews, KeyCode::Char('a'));
    key(&mut reviews, KeyCode::Char('X'));
    key(&mut reviews, KeyCode::Char('p'));
    reviews.jump_to_match(target(&reviews, "cls").unwrap());
    assert_eq!(reviews.queue[reviews.action_cursor].kind.label(), "Close");
    assert!(!reviews.modal() && !reviews.applying());
}

#[test]
fn review_preview_keeps_comments_at_their_lines_and_folds_in_both_layouts() {
    let mut reviews = review();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    for stacked in [false, true] {
        let screen = draw(&mut reviews, &mut terminal, stacked);
        let sorted = [
            "Improve review navigation",
            "Author: author",
            "topic → main",
            "Created: 2026-10-01T07:30:00Z",
            "Last updated: 2026-10-02T09:00:00Z",
            "Status: Open",
            "Request description",
            "passed",
            "Global body",
            "removed text",
            "Inline body",
            "shared text",
        ];
        assert!(
            sorted
                .map(|value| screen.find(value).unwrap())
                .windows(2)
                .all(|p| p[0] < p[1]),
            "{screen}"
        );
        assert_eq!(screen.contains("Diff · stacked"), stacked);
    }
    reviews.focus = Focus::Preview;
    let detail = reviews.detail.as_mut().unwrap();
    detail.cursor = detail
        .lines
        .iter()
        .position(|row| row.target == Target::Thread(1))
        .unwrap();
    key(&mut reviews, KeyCode::Char('f'));
    let screen = draw(&mut reviews, &mut terminal, true);
    assert!(screen.contains("Global body"));
    assert!(!screen.contains("Inline body"));
    key(&mut reviews, KeyCode::Char('F'));
    let screen = draw(&mut reviews, &mut terminal, true);
    assert!(!screen.contains("Global body") && !screen.contains("Inline body"));
    key(&mut reviews, KeyCode::Char('F'));
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Global body") && screen.contains("Inline body"));
}

#[test]
fn review_drafts_pin_the_selected_side_and_stay_separate_from_other_actions() {
    let mut reviews = review();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    draw(&mut reviews, &mut terminal, false);
    key(&mut reviews, KeyCode::Tab);
    let detail = reviews.detail.as_mut().unwrap();
    detail.cursor = detail
        .lines
        .iter()
        .position(|row| row.target == Target::Code(0, 1, None))
        .unwrap();
    key(&mut reviews, KeyCode::Left);
    draw(&mut reviews, &mut terminal, true);
    assert_eq!(
        reviews
            .detail
            .as_ref()
            .unwrap()
            .anchor(Side::New)
            .unwrap()
            .side,
        Side::Old
    );
    draw(&mut reviews, &mut terminal, false);
    key(&mut reviews, KeyCode::Char('i'));
    reviews.paste("This stays on the deletion.");
    key(&mut reviews, KeyCode::Enter);
    let draft = &reviews.drafts[0];
    assert_eq!(
        draft
            .comment
            .anchor
            .as_ref()
            .map(|anchor| (anchor.side, anchor.line, anchor.other)),
        Some((Side::Old, 10, None))
    );
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(
        screen.find("removed text").unwrap() < screen.find("This stays on the deletion.").unwrap()
    );
    key(&mut reviews, KeyCode::Char('a'));
    key(&mut reviews, KeyCode::Char('P'));
    key(&mut reviews, KeyCode::Char('c'));
    reviews.paste("A later draft.");
    key(&mut reviews, KeyCode::Enter);
    assert!(matches!(&reviews.queue[1].kind, PendingKind::Publish(ids) if ids == &[0]));
    key(&mut reviews, KeyCode::Char('p'));
    key(&mut reviews, KeyCode::Down);
    key(&mut reviews, KeyCode::Enter);
    key(&mut reviews, KeyCode::Enter);
    assert!(matches!(
        reviews.modal,
        Some(Modal::Confirm { shown: false, .. })
    ));
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Publish drafts") && screen.contains("This stays on the deletion."));
    assert!(!reviews.applying());
    assert_eq!(reviews.drafts.len(), 2);
    assert!(matches!(
        reviews.queue[0].kind,
        PendingKind::Remote(Mutation::Approve)
    ));
}

#[test]
fn draft_and_pending_block_edits_and_queues_the_selected_draft() {
    let mut reviews = review();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    for text in ["First comment", "Second comment"] {
        key(&mut reviews, KeyCode::Char('c'));
        reviews.paste(text);
        key(&mut reviews, KeyCode::Enter);
    }
    key(&mut reviews, KeyCode::Char('a'));
    key(&mut reviews, KeyCode::Char('p'));
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Drafts 2 / Pending 1") && screen.contains("Approve #7"));
    assert!(screen.contains("Draft #7 · Second comment"));

    key(&mut reviews, KeyCode::Down);
    key(&mut reviews, KeyCode::Down);
    key(&mut reviews, KeyCode::Enter);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Edit draft · #7"));
    reviews.key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        false,
    );
    reviews.paste("Edited second comment");
    key(&mut reviews, KeyCode::Enter);
    key(&mut reviews, KeyCode::Char('P'));
    key(&mut reviews, KeyCode::Enter);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Publish drafts") && screen.contains("Edited second comment"));
    assert_eq!(reviews.drafts[0].comment.body, "First comment");
    assert!(matches!(&reviews.queue[1].kind, PendingKind::Publish(ids) if ids == &[1]));

    key(&mut reviews, KeyCode::Esc);
    key(&mut reviews, KeyCode::Down);
    key(&mut reviews, KeyCode::Delete);
    assert!(matches!(&reviews.queue[2].kind, PendingKind::Cancel(ids) if ids == &[0]));
    key(&mut reviews, KeyCode::Up);
    key(&mut reviews, KeyCode::Delete);
    assert!(matches!(&reviews.queue[1].kind, PendingKind::Cancel(ids) if ids == &[0]));
    assert_eq!(reviews.drafts.len(), 2);
}

#[test]
fn server_sidebar_remains_visible_in_project_and_catalog_views() {
    use super::super::{CatalogUpdate, Repository, ServerList};
    use std::{io, sync::mpsc};

    let mut reviews = review();
    let server = (**reviews.project.as_deref().unwrap()).clone();
    reviews.servers = Some(ServerList {
        entries: vec![server],
        cursor: 0,
        top: 0,
        warning: String::new(),
    });
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();

    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("> Current project") && screen.contains("github.example · gh"));
    assert!(screen.contains("Improve review navigation"));

    key(&mut reviews, KeyCode::BackTab);
    key(&mut reviews, KeyCode::Down);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("> Current project") && screen.contains("Improve review navigation"));

    key(&mut reviews, KeyCode::Enter);
    let (send, receive) = mpsc::channel();
    let catalog = reviews.catalog.as_mut().unwrap();
    catalog.needed = false;
    catalog.updates = Some(receive);
    send.send(CatalogUpdate::Page(vec![
        Repository {
            path: "team/another".into(),
            count: None,
        },
        Repository {
            path: "team/second".into(),
            count: None,
        },
    ]))
    .unwrap();
    reviews.tick(false);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("> github.example · gh") && screen.contains("team/another · Counting"));
    assert!(screen.contains("2 found · Loading"));

    key(&mut reviews, KeyCode::Enter);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(
        screen.contains("> github.example · gh") && screen.contains("github.example/team/another")
    );

    send.send(CatalogUpdate::Page(vec![Repository {
        path: "team/another".into(),
        count: Some(3),
    }]))
    .unwrap();
    send.send(CatalogUpdate::Done(Err(io::Error::other(
        "provider offline",
    ))))
    .unwrap();
    reviews.tick(false);
    key(&mut reviews, KeyCode::Esc);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("team/another · 3") && screen.contains("2 found · R to retry"));
    assert!(screen.contains("team/second · Count unavailable"));
    assert!(screen.contains("Could not finish loading repositories: provider offline"));

    key(&mut reviews, KeyCode::Char('g'));
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("Loading repositories") && !screen.contains("team/another"));
}

#[test]
fn review_drafts_and_queue_keep_the_original_repository_and_account() {
    let mut reviews = review();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    key(&mut reviews, KeyCode::Char('c'));
    reviews.paste("Draft only for team/repo.");
    key(&mut reviews, KeyCode::Enter);
    key(&mut reviews, KeyCode::Char('P'));

    let detail = reviews.detail.take();
    reviews.set_project(Some(Project::fixture("team/another").into()));
    reviews.account = Some(Account {
        id: 42,
        name: "reviewer".into(),
    });
    reviews.detail = detail;
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(!screen.contains("Draft only for team/repo."));
    key(&mut reviews, KeyCode::Char('P'));
    assert_eq!(reviews.queue.len(), 1);

    key(&mut reviews, KeyCode::Char('p'));
    key(&mut reviews, KeyCode::Enter);
    let screen = draw(&mut reviews, &mut terminal, false);
    assert!(screen.contains("github.example/team/repo · gh"));
    assert!(screen.contains("Draft only for team/repo."));
    let target = &reviews.queue[0].target;
    let other_account = Account {
        id: 99,
        name: "other".into(),
    };
    assert!(!target.matches(
        &Project::fixture("team/repo"),
        &other_account,
        &target.request
    ));
    let replacement = Request {
        identity: "replacement-seven".into(),
        ..(*target.request).clone()
    };
    assert!(!target.matches(
        &Project::fixture("team/repo"),
        &target.account,
        &replacement
    ));
}
