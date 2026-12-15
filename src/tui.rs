use crate::links;
mod catalog;
mod preview;
use catalog::{Candidate, Catalog, Project};

use crate::{
    decision, git_project,
    http::{Gateway, Problem},
    login, spec, terminal_build,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Write},
    process::Command,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

const WORKERS: usize = 8;
const REFRESH: Duration = Duration::from_secs(8);
const CATALOG_REFRESH: Duration = Duration::from_secs(30);
const SLOW_AFTER: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq, Eq, Hash)]
enum View {
    Inbox,
    Specs,
    Builds,
    History,
    Build(String),
    Catalog(Catalog, Option<Project>),
}

impl View {
    fn worker(&self) -> usize {
        match self {
            Self::Inbox => 0,
            Self::Builds | Self::History => 1,
            Self::Build(_) => 2,
            Self::Specs => 3,
            Self::Catalog(Catalog::Repositories | Catalog::Workspace, _) => 4,
            Self::Catalog(Catalog::Proposals | Catalog::Candidates | Catalog::Stacks, _) => 5,
            Self::Catalog(Catalog::Checks, _) => 6,
            Self::Catalog(Catalog::Receipts, _) => 7,
        }
    }

    fn load(&self, gateway: &Gateway) -> Result<Value, Problem> {
        match self {
            Self::Inbox => gateway.get(&["approval-queue"], &[]),
            Self::Specs => gateway.get(&["intent-drafts"], &[]),
            Self::Builds | Self::History => gateway.get(&["runs"], &[]),
            Self::Build(id) => gateway.get(&["runs", id], &[]),
            Self::Catalog(catalog, project) => catalog.load(gateway, project.as_ref()),
        }
    }

    fn refresh_interval(&self) -> Duration {
        match self {
            Self::Catalog(
                Catalog::Repositories
                | Catalog::Checks
                | Catalog::Receipts
                | Catalog::Stacks
                | Catalog::Workspace,
                _,
            ) => CATALOG_REFRESH,
            _ => REFRESH,
        }
    }

    fn row_key(&self) -> Option<&'static str> {
        match self {
            Self::Inbox | Self::Specs | Self::Catalog(..) => Some("items"),
            Self::Builds | Self::History => Some("runs"),
            Self::Build(_) => None,
        }
    }

    fn rows<'a>(&self, data: &'a Value) -> &'a [Value] {
        self.row_key()
            .and_then(|key| data[key].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct Snapshot {
    data: Value,
    selected: ListState,
    updated: Option<Instant>,
    source_ok: bool,
    error: Option<String>,
}

enum ReviewUpdate {
    Link(Url),
    WorkflowLink(Url),
    WorkflowFinished(Result<Value, Problem>),
    Finished(Result<decision::Answer, Problem>),
    ProposalFinished(Result<Url, Problem>),
    SpecLoaded(String, Result<Value, Problem>),
    SpecSaved(Result<Value, Problem>),
}

struct DraftSave {
    id: Option<String>,
    revision: u64,
    prose: String,
    key: String,
}

struct Screen {
    view: View,
    generation: u64,
    snapshot: Snapshot,
    cache: HashMap<View, Snapshot>,
    narrow_preview: bool,
    detail_return: View,
    technical: bool,
    help: bool,
    search: Option<String>,
    slow: bool,
    link: Option<Url>,
    review_link: Option<Url>,
    review_status: Option<String>,
    confirm_proposal: Option<Candidate>,
    draft_retry: Option<DraftSave>,
    saved_spec: Option<String>,
}

impl Screen {
    fn change(&mut self, view: View) {
        if self.view == view {
            return;
        }
        let snapshot = self.cache.remove(&view).unwrap_or_default();
        let previous = std::mem::replace(&mut self.view, view);
        let previous_snapshot = std::mem::replace(&mut self.snapshot, snapshot);
        if let View::Catalog(kind, _) = previous {
            // Keep one cached selection per catalog without mixing repositories.
            self.cache
                .retain(|view, _| !matches!(view, View::Catalog(old, _) if *old == kind));
        }
        if !matches!(previous, View::Build(_)) {
            self.cache.insert(previous, previous_snapshot);
        }
        self.generation += 1;
        self.narrow_preview = false;
        self.help = false;
        self.search = None;
        self.slow = false;
        self.link = None;
    }

    fn update(&mut self, result: Result<Value, Problem>) {
        self.slow = false;
        match result {
            Ok(mut value) => {
                let mut data = value["data"].take();
                if matches!(self.view, View::Builds | View::History) {
                    if let Some(rows) = data["runs"].as_array_mut() {
                        rows.retain(|row| preview::history(row) == (self.view == View::History));
                        rows.sort_by(|a, b| {
                            b["updated_at"].as_str().cmp(&a["updated_at"].as_str())
                        });
                    }
                }
                self.snapshot.source_ok = value
                    .pointer("/sources/build/status")
                    .and_then(Value::as_str)
                    == Some("ok");
                let partial = value
                    .pointer("/sources/build/status")
                    .and_then(Value::as_str)
                    == Some("partial");
                if self.snapshot.source_ok || partial {
                    let selected_id = if self.view == View::Specs {
                        self.saved_spec
                            .as_deref()
                            .or_else(|| self.row()["id"].as_str())
                    } else {
                        self.row()["id"].as_str()
                    };
                    if let Some(key) = self.view.row_key() {
                        if let Some(rows) = data[key].as_array_mut() {
                            // Keep the order of visible items across refreshes.
                            let prior: HashMap<_, _> = self
                                .view
                                .rows(&self.snapshot.data)
                                .iter()
                                .enumerate()
                                .filter_map(|(index, row)| Some((row["id"].as_str()?, index)))
                                .collect();
                            if partial {
                                for row in self.view.rows(&self.snapshot.data) {
                                    if !rows.iter().any(|new| new["id"] == row["id"]) {
                                        rows.push(row.clone());
                                    }
                                }
                            }
                            rows.sort_by_key(|row| {
                                row["id"]
                                    .as_str()
                                    .and_then(|id| prior.get(id).copied())
                                    .unwrap_or(usize::MAX)
                            });
                        }
                    }
                    let rows = self.view.rows(&data);
                    let selected = selected_id
                        .and_then(|id| rows.iter().position(|row| row["id"] == id))
                        .or_else(|| (!rows.is_empty()).then_some(0));
                    if selected.and_then(|index| rows[index]["id"].as_str()) != selected_id {
                        self.link = None;
                    }
                    if self.view == View::Specs
                        && self.saved_spec.as_deref().is_some_and(|id| {
                            selected.and_then(|index| rows[index]["id"].as_str()) == Some(id)
                        })
                    {
                        self.saved_spec = None;
                    }
                    self.snapshot.selected.select(selected);
                    self.snapshot.data = data;
                    if self.snapshot.source_ok {
                        self.snapshot.updated = Some(Instant::now());
                    }
                }
                self.snapshot.error = (!self.snapshot.source_ok).then(|| {
                    if partial {
                        match self.view {
                            View::Inbox => {
                                "Inbox is incomplete. Some decisions could not be loaded."
                            }
                            View::Catalog(..) => "Some data could not be loaded.",
                            _ => "Some build data could not be loaded.",
                        }
                        .to_owned()
                    } else {
                        "Dengel could not refresh this view.".to_owned()
                    }
                });
            }
            Err(error) => {
                self.snapshot.source_ok = false;
                self.snapshot.error = Some(format!("Refresh failed: {}", error.message));
            }
        }
    }

    fn row(&self) -> &Value {
        self.snapshot
            .selected
            .selected()
            .and_then(|index| self.view.rows(&self.snapshot.data).get(index))
            .unwrap_or(&Value::Null)
    }

    fn project(&self) -> Option<Project> {
        let repos = View::Catalog(Catalog::Repositories, None);
        match &self.view {
            View::Catalog(Catalog::Repositories, _) => Catalog::project(self.row()),
            View::Catalog(_, Some(project)) => Some(project.clone()),
            _ => {
                let snapshot = self.cache.get(&repos)?;
                Catalog::project(
                    repos
                        .rows(&snapshot.data)
                        .get(snapshot.selected.selected()?)?,
                )
            }
        }
    }

    fn shift(&mut self, delta: isize) {
        let len = self.view.rows(&self.snapshot.data).len();
        if len > 0 {
            let index = self.snapshot.selected.selected().unwrap_or(0);
            let next = Some(index.saturating_add_signed(delta).min(len - 1));
            if next == self.snapshot.selected.selected() {
                return;
            }
            self.snapshot.selected.select(next);
            self.link = None;
        }
    }
}

pub fn run(no_browser: bool) -> Result<(), Problem> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Problem::input("dengel tui needs an interactive terminal"));
    }
    let panel = login::panel(&Gateway::base_from_env()?)?;
    let (results, updates) = mpsc::channel();
    // Each view has one worker so a slow Inbox cannot delay Builds or build detail.
    let requests = std::array::from_fn(|worker| {
        let (requests, views) = mpsc::channel::<(u64, View)>();
        let results = results.clone();
        thread::spawn(move || {
            let mut gateway = None;
            while let Ok((generation, view)) = views.recv() {
                let mut load = || {
                    if matches!(view, View::Catalog(Catalog::Workspace, _)) {
                        return Ok(Catalog::workspace());
                    }
                    if gateway.is_none() {
                        gateway = Some(Gateway::from_env()?);
                    }
                    view.load(gateway.as_ref().expect("connected"))
                };
                let mut result = load();
                if matches!(&result, Err(error) if error.status == Some(401)) {
                    gateway = None;
                    result = Gateway::from_env().and_then(|new| {
                        let result = view.load(&new);
                        gateway = Some(new);
                        result
                    });
                }
                if results.send((worker, generation, result)).is_err() {
                    break;
                }
            }
        });
        requests
    });
    drop(results);

    let terminal_error = |_| Problem::operation("terminal_failed", "could not use this terminal");
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => {
            ratatui::restore();
            return Err(terminal_error(error));
        }
    };
    let result = event_loop(&mut terminal, panel, no_browser, requests, updates);
    ratatui::restore();
    result.map_err(terminal_error)
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    panel: Url,
    no_browser: bool,
    requests: [mpsc::Sender<(u64, View)>; WORKERS],
    updates: Receiver<(usize, u64, Result<Value, Problem>)>,
) -> io::Result<()> {
    let mut screen = Screen {
        view: View::Inbox,
        generation: 0,
        snapshot: Snapshot::default(),
        cache: HashMap::new(),
        narrow_preview: false,
        detail_return: View::Builds,
        technical: false,
        help: false,
        search: None,
        slow: false,
        link: None,
        review_link: None,
        review_status: None,
        confirm_proposal: None,
        draft_retry: None,
        saved_spec: None,
    };
    let mut review = None::<Receiver<ReviewUpdate>>;
    let mut next = Some(Instant::now());
    let mut waiting_since = Instant::now();
    let mut busy = [false; WORKERS];
    let mut redraw = true;
    let mut last_age = None;
    loop {
        loop {
            match updates.try_recv() {
                Ok((worker, generation, result)) => {
                    busy[worker] = false;
                    if generation == screen.generation {
                        screen.update(result);
                        next.get_or_insert_with(|| Instant::now() + screen.view.refresh_interval());
                        redraw = true;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::other("Dengel request workers stopped"));
                }
            }
        }
        if let Some(updates) = &review {
            match updates.try_recv() {
                Ok(ReviewUpdate::Link(url)) => {
                    if !no_browser {
                        let _ = login::open_browser(&url);
                    }
                    screen.review_link = Some(url);
                    screen.review_status = Some(
                        "Waiting for a recorded decision. Review and save in the browser.".into(),
                    );
                    redraw = true;
                }
                Ok(ReviewUpdate::WorkflowLink(url)) => {
                    if !no_browser {
                        let _ = login::open_browser(&url);
                    }
                    screen.review_link = Some(url);
                    screen.review_status = Some("Waiting for the outcome in the Panel.".into());
                    redraw = true;
                }
                Ok(ReviewUpdate::WorkflowFinished(result)) => {
                    review = None;
                    screen.review_status = Some(match result {
                        Ok(outcome) => workflow_status(&outcome),
                        Err(error) => format!("Review: {}", error.message),
                    });
                    next = Some(Instant::now());
                    redraw = true;
                }
                Ok(ReviewUpdate::Finished(result)) => {
                    review = None;
                    screen.review_link = None;
                    screen.review_status = Some(match result {
                        Ok(answer) => format!("Recorded decision: {}", clean(&answer.label)),
                        Err(error) => format!("Decision review: {}", error.message),
                    });
                    next = Some(Instant::now());
                    redraw = true;
                }
                Ok(ReviewUpdate::ProposalFinished(result)) => {
                    review = None;
                    screen.review_status = Some(match result {
                        Ok(url) => {
                            screen.review_link = Some(url);
                            "Proposal created. Open the link to review it.".into()
                        }
                        Err(error) if error.code == "candidate_moved" => {
                            "The branch moved. Refresh and review the new commit before proposing.".into()
                        }
                        Err(error) if error.code == "stale_base" => {
                            "Main moved. Rebase and push the candidate before proposing.".into()
                        }
                        Err(error) if error.code == "checks_not_approved" => {
                            "A workspace owner or maintainer must approve this repository's checks first.".into()
                        }
                        Err(error) => format!("Proposal: {}", error.message),
                    });
                    next = Some(Instant::now());
                    redraw = true;
                }
                Ok(ReviewUpdate::SpecLoaded(id, result)) => {
                    review = None;
                    match result {
                        Ok(record)
                            if record["sources"]["build"]["status"] == "ok"
                                && record["data"]["id"] == id =>
                        {
                            let Some((revision, prose)) = spec::draft_text(&record["data"]) else {
                                screen.review_status = Some(
                                    "Dengel returned no editable text for this revision.".into(),
                                );
                                redraw = true;
                                continue;
                            };
                            screen.review_status = match edit_text(terminal, prose) {
                                Ok(Some((text, true))) if text != prose => {
                                    start_spec_save(
                                        &mut screen,
                                        id,
                                        revision,
                                        text,
                                        new_spec_key(),
                                        &mut review,
                                    );
                                    Some("Saving draft spec…".into())
                                }
                                Ok(Some((text, false))) => {
                                    screen.draft_retry = Some(DraftSave {
                                        id: Some(id),
                                        revision,
                                        prose: text,
                                        key: new_spec_key(),
                                    });
                                    Some("Editor cancelled; unsaved text kept locally.".into())
                                }
                                Ok(None | Some((_, true))) => Some("Draft spec unchanged.".into()),
                                Err(error) => Some(format!("Editor: {error}")),
                            };
                        }
                        Ok(_) => {
                            screen.review_status =
                                Some("Dengel could not confirm this draft.".into())
                        }
                        Err(error) => {
                            screen.review_status = Some(format!("Spec: {}", error.message))
                        }
                    }
                    redraw = true;
                }
                Ok(ReviewUpdate::SpecSaved(result)) => {
                    match result {
                        Ok(record) => {
                            screen.draft_retry = None;
                            screen.saved_spec = record["data"]["id"].as_str().map(str::to_owned);
                            screen.review_status = Some("Draft spec saved.".into());
                            next = Some(Instant::now());
                        }
                        Err(error) if error.status == Some(409) => {
                            screen.review_status = Some("Draft changed in Dengel. Press x to save your text locally, then e to load the current draft.".into());
                        }
                        Err(error) => {
                            let retry = if screen
                                .draft_retry
                                .as_ref()
                                .is_some_and(|draft| draft.id.is_some())
                            {
                                'e'
                            } else {
                                'n'
                            };
                            screen.review_status = Some(format!(
                                "Spec save failed: {}. Press {retry} to retry, or x to save your text locally.",
                                error.message,
                            ));
                        }
                    }
                    review = None;
                    redraw = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    review = None;
                    screen.review_link = None;
                    screen.review_status = Some(
                        "Dengel could not check the result. Open the review in the panel.".into(),
                    );
                    redraw = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let worker = screen.view.worker();
        if !busy[worker] && next.is_some_and(|at| Instant::now() >= at) {
            requests[worker]
                .send((screen.generation, screen.view.clone()))
                .map_err(io::Error::other)?;
            next = None;
            busy[worker] = true;
        }
        if !screen.slow
            && screen.snapshot.data.is_null()
            && screen.snapshot.error.is_none()
            && waiting_since.elapsed() >= SLOW_AFTER
        {
            screen.slow = true;
            redraw = true;
        }
        let age = screen.snapshot.updated.map(|at| at.elapsed().as_secs());
        if age != last_age {
            last_age = age;
            redraw = true;
        }
        if redraw {
            terminal.draw(|frame| draw(frame, &mut screen))?;
            redraw = false;
        }
        if !event::poll(Duration::from_millis(150))? {
            continue;
        }
        let key = match event::read()? {
            Event::Key(key) => key,
            Event::Resize(..) => {
                redraw = true;
                continue;
            }
            _ => continue,
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        redraw = true;
        if screen.confirm_proposal.is_some() {
            match key.code {
                KeyCode::Esc => screen.confirm_proposal = None,
                KeyCode::Enter => {
                    if let (Some(candidate), View::Catalog(Catalog::Candidates, Some(project))) =
                        (screen.confirm_proposal.take(), &screen.view)
                    {
                        let (sender, updates) = mpsc::channel();
                        let project = project.clone();
                        let panel = panel.clone();
                        review = Some(updates);
                        screen.review_link = None;
                        screen.review_status = Some("Creating proposal…".into());
                        thread::spawn(move || {
                            let result = Gateway::from_env()
                                .and_then(|gateway| candidate.propose(&gateway, &project, &panel));
                            let _ = sender.send(ReviewUpdate::ProposalFinished(result));
                        });
                    }
                }
                _ => {}
            }
            continue;
        }
        let generation = screen.generation;
        if let Some(query) = &mut screen.search {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => screen.search = None,
                KeyCode::Backspace => {
                    query.pop();
                }
                KeyCode::Char(c) if !c.is_control() => query.push(c),
                _ => {}
            }
            if let Some(query) = screen.search.as_ref().filter(|q| !q.is_empty()) {
                let needle = query.to_lowercase();
                let result = screen
                    .view
                    .rows(&screen.snapshot.data)
                    .iter()
                    .position(|row| {
                        let searchable = if screen.view == View::Inbox {
                            format!(
                                "{} {} {}",
                                preview::inbox_title(row),
                                preview::inbox_subject(row),
                                field(row, "question", "")
                            )
                        } else if let View::Catalog(catalog, _) = screen.view {
                            format!("{} {}", catalog.label(row).join(" "), field(row, "id", ""))
                        } else if screen.view == View::Specs {
                            field(row, "prose_preview", "")
                        } else {
                            format!(
                                "{} {}",
                                field(row, "title", ""),
                                field(row, "repository", "")
                            )
                        };
                        searchable.to_lowercase().contains(&needle)
                    });
                if let Some(index) = result {
                    screen.snapshot.selected.select(Some(index));
                    screen.link = None;
                }
            }
            continue;
        }
        match key.code {
            KeyCode::Char('q') => return Ok(()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
            KeyCode::Char('i') => screen.change(View::Inbox),
            KeyCode::Char('s') => screen.change(View::Specs),
            KeyCode::Char('b') => screen.change(View::Builds),
            KeyCode::Char('h') => screen.change(View::History),
            KeyCode::Char('t') => screen.change(View::Catalog(Catalog::Repositories, None)),
            KeyCode::Char('v') => screen.change(View::Catalog(Catalog::Receipts, None)),
            KeyCode::Char('w') => screen.change(View::Catalog(Catalog::Workspace, None)),
            KeyCode::Char('p' | 'c' | 'l') => {
                let catalog = match key.code {
                    KeyCode::Char('p') => Catalog::Proposals,
                    KeyCode::Char('c') => Catalog::Checks,
                    _ => Catalog::Stacks,
                };
                screen.change(View::Catalog(catalog, screen.project()));
            }
            KeyCode::Esc
                if matches!(
                    screen.view,
                    View::Catalog(Catalog::Proposals | Catalog::Checks | Catalog::Stacks, _)
                ) && !screen.help
                    && !screen.narrow_preview =>
            {
                screen.change(View::Catalog(Catalog::Repositories, None));
            }
            KeyCode::Esc
                if matches!(screen.view, View::Catalog(Catalog::Candidates, _))
                    && !screen.help
                    && !screen.narrow_preview =>
            {
                screen.change(View::Catalog(Catalog::Proposals, screen.project()));
            }
            KeyCode::Char('/') if !matches!(screen.view, View::Build(_)) => {
                screen.search = Some(String::new())
            }
            KeyCode::Char('?') => screen.help = !screen.help,
            KeyCode::Esc if screen.help => screen.help = false,
            KeyCode::Esc if matches!(screen.view, View::Build(_)) => {
                screen.change(screen.detail_return.clone());
            }
            KeyCode::Esc => screen.narrow_preview = false,
            KeyCode::Up | KeyCode::Char('k') => screen.shift(-1),
            KeyCode::Down | KeyCode::Char('j') => screen.shift(1),
            KeyCode::Char('r') => next = Some(Instant::now()),
            KeyCode::Char('d') if matches!(screen.view, View::Build(_)) => {
                screen.technical = !screen.technical;
            }
            KeyCode::Enter
                if terminal.size()?.width < SPLIT_WIDTH
                    && !screen.narrow_preview
                    && !screen.row().is_null() =>
            {
                screen.narrow_preview = true
            }
            KeyCode::Enter | KeyCode::Char('d')
                if matches!(screen.view, View::Builds | View::History) =>
            {
                if let Some(id) = screen.row()["id"].as_str().map(str::to_owned) {
                    screen.detail_return = screen.view.clone();
                    screen.technical = key.code == KeyCode::Char('d');
                    screen.change(View::Build(id));
                }
            }
            KeyCode::Char('a')
                if review.is_none()
                    && screen.view == View::Inbox
                    && decision::can_follow(screen.row()) =>
            {
                let item = screen.row()["id"].as_str().expect("known item").to_owned();
                let build = screen.row()["build_id"]
                    .as_str()
                    .expect("known build")
                    .to_owned();
                let (sender, updates) = mpsc::channel();
                review = Some(updates);
                screen.review_status = Some("Loading the decision for browser review…".into());
                thread::spawn(move || {
                    let result = Gateway::from_env().and_then(|gateway| {
                        decision::follow(gateway, &item, Some(&build), |url| {
                            let _ = sender.send(ReviewUpdate::Link(url));
                        })
                    });
                    let _ = sender.send(ReviewUpdate::Finished(result));
                });
            }
            KeyCode::Char('n')
                if matches!(screen.view, View::Catalog(Catalog::Repositories, _)) =>
            {
                open_link(&mut screen, Catalog::new_repository(&panel), no_browser);
            }
            KeyCode::Char('n')
                if matches!(screen.view, View::Catalog(Catalog::Proposals, Some(_))) =>
            {
                screen.change(View::Catalog(Catalog::Candidates, screen.project()));
            }
            KeyCode::Char('a')
                if review.is_none()
                    && matches!(screen.view, View::Catalog(Catalog::Candidates, Some(_))) =>
            {
                screen.confirm_proposal = Candidate::from_row(screen.row());
            }
            KeyCode::Char('g' | 'a')
                if review.is_none()
                    && matches!(screen.view, View::Catalog(Catalog::Proposals, Some(_))) =>
            {
                if let (Some(project), Some(id)) = (
                    screen.project(),
                    screen.row()["id"].as_str().map(str::to_owned),
                ) {
                    let checks = key.code == KeyCode::Char('g');
                    review = Some(begin_workflow(&mut screen, move |gateway, sender| {
                        let section = if checks {
                            "checks-heading"
                        } else {
                            "pull-request"
                        };
                        git_project::follow_proposal_with(
                            &gateway,
                            &project.id,
                            &id,
                            section,
                            |url| {
                                let _ = sender.send(ReviewUpdate::WorkflowLink(url));
                            },
                        )
                    }));
                }
            }
            KeyCode::Char('n') if screen.view == View::Specs && review.is_none() => {
                if screen
                    .draft_retry
                    .as_ref()
                    .is_some_and(|draft| draft.id.is_some())
                {
                    screen.review_status =
                        Some("An edit is still unsaved. Press x to save it locally first.".into());
                    continue;
                }
                let retry = screen.draft_retry.take();
                let (initial, key) = retry
                    .as_ref()
                    .map_or((String::new(), new_spec_key()), |draft| {
                        (draft.prose.clone(), draft.key.clone())
                    });
                match edit_text(terminal, &initial) {
                    Ok(Some((prose, true))) if !prose.trim().is_empty() || retry.is_some() => {
                        let key = if retry.as_ref().is_some_and(|draft| draft.prose == prose) {
                            key
                        } else {
                            new_spec_key()
                        };
                        start_spec_save(&mut screen, String::new(), 0, prose, key, &mut review);
                    }
                    Ok(Some((prose, false))) => {
                        let key = if prose == initial {
                            key
                        } else {
                            new_spec_key()
                        };
                        screen.draft_retry = Some(DraftSave {
                            id: None,
                            revision: 0,
                            prose,
                            key,
                        });
                        screen.review_status = Some(
                            "Editor cancelled; unsaved text kept locally. Press n to resume."
                                .into(),
                        );
                    }
                    Ok(None | Some((_, true))) => {
                        if let Some(draft) = retry {
                            screen.draft_retry = Some(draft);
                        }
                        screen.review_status =
                            Some("Spec creation cancelled; no draft saved.".into());
                    }
                    Err(error) => {
                        screen.draft_retry = retry;
                        screen.review_status = Some(format!("Editor: {error}"));
                    }
                }
            }
            KeyCode::Char('e') if screen.view == View::Specs && review.is_none() => {
                if let Some(id) = screen.row()["id"].as_str().map(str::to_owned) {
                    if screen
                        .draft_retry
                        .as_ref()
                        .is_some_and(|draft| draft.id.as_deref() != Some(&id))
                    {
                        screen.review_status = Some(
                            "Another draft has unsaved text. Press x to save it locally first."
                                .into(),
                        );
                        continue;
                    }
                    if let Some(draft) = screen
                        .draft_retry
                        .take()
                        .filter(|draft| draft.id.as_deref() == Some(&id))
                    {
                        match edit_text(terminal, &draft.prose) {
                            Ok(Some((prose, true))) => {
                                let key = if prose == draft.prose {
                                    draft.key
                                } else {
                                    new_spec_key()
                                };
                                start_spec_save(
                                    &mut screen,
                                    id,
                                    draft.revision,
                                    prose,
                                    key,
                                    &mut review,
                                );
                                screen.review_status = Some("Saving draft spec…".into());
                            }
                            Ok(Some((prose, false))) => {
                                let key = if prose == draft.prose {
                                    draft.key
                                } else {
                                    new_spec_key()
                                };
                                screen.draft_retry = Some(DraftSave {
                                    id: Some(id),
                                    revision: draft.revision,
                                    prose,
                                    key,
                                });
                                screen.review_status =
                                    Some("Editor cancelled; unsaved text kept locally.".into());
                            }
                            Ok(None) => {
                                screen.draft_retry = Some(draft);
                                screen.review_status =
                                    Some("Spec edit cancelled; unsaved text kept.".into());
                            }
                            Err(error) => {
                                screen.draft_retry = Some(draft);
                                screen.review_status = Some(format!("Editor: {error}"));
                            }
                        }
                        continue;
                    }
                    let (sender, updates) = mpsc::channel();
                    review = Some(updates);
                    screen.review_status = Some("Loading draft for editing…".into());
                    thread::spawn(move || {
                        let result = Gateway::from_env()
                            .and_then(|gateway| gateway.get(&["intent-drafts", &id], &[]));
                        let _ = sender.send(ReviewUpdate::SpecLoaded(id, result));
                    });
                }
            }
            KeyCode::Char('x') if screen.view == View::Specs && review.is_none() => {
                if let Some(draft) = &screen.draft_retry {
                    match editor_file(&draft.prose) {
                        Ok(path) => {
                            screen.draft_retry = None;
                            screen.review_status =
                                Some(format!("Unsaved text saved to {}.", path.display()));
                        }
                        Err(error) => {
                            screen.review_status =
                                Some(format!("Could not save a local copy: {error}"))
                        }
                    }
                }
            }
            KeyCode::Char('a' | 'g' | 'u')
                if matches!(screen.view, View::Builds | View::Build(_)) =>
            {
                let id = match &screen.view {
                    View::Build(id) => Some(id.as_str()),
                    _ => screen.row()["id"].as_str(),
                };
                if key.code == KeyCode::Char('u') {
                    if let Some(id) = id.map(str::to_owned).filter(|_| review.is_none()) {
                        review = Some(begin_workflow(&mut screen, move |gateway, sender| {
                            terminal_build::follow_autopilot_with(&gateway, &id, |url| {
                                let _ = sender.send(ReviewUpdate::WorkflowLink(url));
                            })
                        }));
                    }
                    continue;
                }
                let url = id.and_then(|id| match key.code {
                    KeyCode::Char('g') => links::start_build(&panel, id),
                    _ => links::review_build(&panel, id),
                });
                open_link(&mut screen, url, no_browser);
            }
            KeyCode::Char('o') | KeyCode::Char('y') => {
                let url = match &screen.view {
                    View::Specs => screen.row()["id"]
                        .as_str()
                        .and_then(|id| links::spec(&panel, id)),
                    View::Inbox => links::inbox(&panel, screen.row()),
                    View::Catalog(catalog, project) => {
                        catalog.link(&panel, project.as_ref(), screen.row())
                    }

                    View::Build(id) => links::run_action(&panel, id, &screen.snapshot.data["run"]),
                    _ => screen.row()["id"]
                        .as_str()
                        .and_then(|id| links::run_action(&panel, id, screen.row())),
                };
                if let Some(url) = url {
                    if key.code == KeyCode::Char('y') {
                        // OSC 52 copies through the terminal, including over SSH when supported.
                        let mut stdout = io::stdout().lock();
                        write!(stdout, "\x1b]52;c;{}\x07", STANDARD.encode(url.as_str()))?;
                        stdout.flush()?;
                    } else if !no_browser {
                        let _ = login::open_browser(&url);
                    }
                    screen.link = Some(url);
                }
            }
            _ => {}
        }
        if screen.generation != generation {
            next = Some(Instant::now());
            waiting_since = Instant::now();
        }
    }
}

fn begin_workflow(
    screen: &mut Screen,
    follow: impl FnOnce(Gateway, &mpsc::Sender<ReviewUpdate>) -> Result<(Value, u8, bool), Problem>
        + Send
        + 'static,
) -> Receiver<ReviewUpdate> {
    let (sender, updates) = mpsc::channel();
    screen.review_link = None;
    screen.review_status = Some("Loading the current review…".into());
    thread::spawn(move || {
        let outcome = Gateway::from_env()
            .and_then(|gateway| follow(gateway, &sender))
            .map(|(outcome, _, _)| outcome);
        let _ = sender.send(ReviewUpdate::WorkflowFinished(outcome));
    });
    updates
}

fn workflow_status(outcome: &Value) -> String {
    match outcome["status"].as_str() {
        Some("landed") => "Merged. Signed receipt recorded.".into(),
        Some("hosted_checks_complete") => {
            "Hosted checks finished. Open the Panel for results.".into()
        }
        Some("autopilot_authorized" | "authorized" | "already_authorized") => {
            "Autopilot approval recorded for this plan and quote.".into()
        }
        Some("authorization_not_updated") => "No new Autopilot approval was recorded.".into(),
        Some(
            "rejected"
            | "superseded"
            | "stale_base"
            | "candidate_changed"
            | "expired"
            | "invalidated"
            | "refused_or_cancelled",
        ) => {
            format!(
                "Review: {}",
                field(outcome, "status", "Unavailable").replace('_', " ")
            )
        }
        _ => match outcome["verdict"].as_str() {
            Some("verified") => "Guard checks passed.".into(),
            Some("failed") => "Guard checks failed.".into(),
            Some("inconclusive") => "Guard checks were inconclusive.".into(),
            _ => "Review outcome recorded. Open the Panel for details.".into(),
        },
    }
}

fn open_link(screen: &mut Screen, url: Option<Url>, no_browser: bool) {
    if let Some(url) = url {
        if !no_browser {
            let _ = login::open_browser(&url);
        }
        screen.link = Some(url);
    }
}

fn new_spec_key() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("tui-spec-{}-{nanos:032x}", std::process::id())
}

fn start_spec_save(
    screen: &mut Screen,
    id: String,
    revision: u64,
    prose: String,
    key: String,
    review: &mut Option<Receiver<ReviewUpdate>>,
) {
    let draft = DraftSave {
        id: (!id.is_empty()).then_some(id),
        revision,
        prose,
        key,
    };
    let (sender, updates) = mpsc::channel();
    let save = DraftSave {
        id: draft.id.clone(),
        revision: draft.revision,
        prose: draft.prose.clone(),
        key: draft.key.clone(),
    };
    screen.draft_retry = Some(draft);
    *review = Some(updates);
    thread::spawn(move || {
        let result = Gateway::from_env()
            .and_then(|gateway| match save.id.as_deref() {
                Some(id) => spec::save_edit(&gateway, id, save.revision, &save.prose, &save.key),
                None => spec::save_new(&gateway, &save.prose, &save.key),
            })
            .and_then(|record| {
                let id = record["data"]["id"].as_str().filter(|id| !id.is_empty());
                if record["sources"]["build"]["status"] == "ok"
                    && id.is_some()
                    && save
                        .id
                        .as_deref()
                        .is_none_or(|expected| id == Some(expected))
                    && record["data"]["revision"]
                        .as_u64()
                        .is_some_and(|revision| revision > save.revision)
                {
                    Ok(record)
                } else {
                    Err(Problem::operation(
                        "spec_save_unconfirmed",
                        "Dengel did not confirm the saved revision",
                    ))
                }
            });
        let _ = sender.send(ReviewUpdate::SpecSaved(result));
    });
}

fn editor_file(initial: &str) -> io::Result<std::path::PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("dengel-spec-{}-{stamp}.md", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    if let Err(error) = file.write_all(initial.as_bytes()) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn edit_text(terminal: &mut DefaultTerminal, initial: &str) -> io::Result<Option<(String, bool)>> {
    use ratatui::crossterm::{cursor, execute, terminal as screen};

    let path = editor_file(initial)?;
    if let Err(error) = ratatui::try_restore() {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    let editor = std::env::var_os("VISUAL")
        .or_else(|| std::env::var_os("EDITOR"))
        .unwrap_or_else(|| "vi".into());
    let status = Command::new(editor).arg(&path).status();
    let content = fs::read_to_string(&path);
    let _ = fs::remove_file(path);
    screen::enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        screen::EnterAlternateScreen,
        screen::Clear(screen::ClearType::All),
        cursor::MoveTo(0, 0)
    )?;
    *terminal = DefaultTerminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
    let status = status?;
    content.map(|content| Some((content, status.success())))
}

// Deliberately render API text as text: never pass terminal control bytes through.
fn field(value: &Value, key: &str, fallback: &str) -> String {
    clean(value[key].as_str().unwrap_or(fallback))
}

pub(crate) fn clean(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

const LIME: Color = Color::Rgb(201, 242, 39);
const SPLIT_WIDTH: u16 = 80;

fn draw(frame: &mut ratatui::Frame, screen: &mut Screen) {
    let compact = frame.area().width < 62;
    let [header, content, footer] = Layout::vertical([
        Constraint::Length(if compact { 3 } else { 2 }),
        Constraint::Min(1),
        Constraint::Length(if screen.review_link.is_some() || screen.link.is_some() {
            6
        } else if screen.review_status.is_some() {
            3
        } else {
            2
        }),
    ])
    .areas(frame.area());
    let active = Style::default()
        .fg(LIME)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let tab = |label, view| {
        if screen.view == view
            || matches!(&screen.view, View::Build(_)) && screen.detail_return == view
        {
            Span::styled(label, active)
        } else {
            Span::raw(label)
        }
    };
    let catalog_tab = |label, kind| {
        if matches!(screen.view, View::Catalog(current, _) if current == kind) {
            Span::styled(label, active)
        } else {
            Span::raw(label)
        }
    };
    let status = if screen.snapshot.error.is_some() {
        "   Refresh incomplete".to_owned()
    } else if let Some(updated) = screen.snapshot.updated {
        format!("   Updated {}s ago", updated.elapsed().as_secs())
    } else if screen.slow {
        "   Waiting for Dengel".to_owned()
    } else {
        String::new()
    };
    let mut git = vec![
        Span::raw(" Git "),
        catalog_tab(" t Repositories ", Catalog::Repositories),
        catalog_tab(" p Proposals ", Catalog::Proposals),
        catalog_tab(" l Stacks ", Catalog::Stacks),
    ];
    let guard = [
        Span::raw(" Guard "),
        catalog_tab(" c Checks ", Catalog::Checks),
        catalog_tab(" v Receipts ", Catalog::Receipts),
        catalog_tab(" w Workspace ", Catalog::Workspace),
    ];
    let mut tabs = vec![Line::from(vec![
        Span::styled(" Dengel  ", Style::default().add_modifier(Modifier::BOLD)),
        tab(" i Inbox ", View::Inbox),
        tab(" s Specs ", View::Specs),
        tab(" b Builds ", View::Builds),
        tab(" h History ", View::History),
        Span::raw(status),
    ])];
    if compact {
        tabs.push(Line::from(git));
        tabs.push(Line::from(guard.to_vec()));
    } else {
        git.extend(guard);
        tabs.push(Line::from(git));
    }
    frame.render_widget(Paragraph::new(tabs), header);

    if let Some(candidate) = &screen.confirm_proposal {
        let text = format!(
            "Propose {} for review?\n\nCommit {}\n\nEnter Create proposal   Esc Cancel",
            candidate.reference, candidate.head
        );
        frame.render_widget(
            Paragraph::new(text)
                .block(Block::bordered().title(" Confirm proposal "))
                .wrap(Wrap { trim: true }),
            content,
        );
    } else if screen.help {
        frame.render_widget(Paragraph::new(
            "↑/↓ or j/k   Select item\ni/s/b/h      Build views\nt/p/l        Repositories, proposals and stacks\nc/v/w        Checks, signed receipts and workspace setup\nEnter/Esc    Preview, follow build, or return\no             Open exact item in panel\na             Review a decision, plan or proposal, or select a candidate\nn             New spec, repository or proposal in the current view\ne             Edit the selected spec\ng             Open build start or follow proposal checks\nu             Review Autopilot and follow the result\ny             Copy and show panel link\nd             Toggle technical build detail\n/             Find in this view\nr             Refresh\nq             Quit",
        ).block(Block::bordered().title(" Keyboard shortcuts ")).wrap(Wrap { trim: false }), content);
    } else if let View::Build(id) = &screen.view {
        let body = if screen.snapshot.data.is_null() && screen.snapshot.error.is_some() {
            "Build unavailable.".to_owned()
        } else if screen.snapshot.data.is_null() {
            "Loading build…".to_owned()
        } else if screen.technical {
            build_text(
                &screen.snapshot.data,
                content.height.saturating_sub(10).into(),
            )
        } else {
            preview::build_detail(&screen.snapshot.data)
        };
        let title = if screen.technical {
            format!(" Technical detail · {} ", clean(id))
        } else {
            " Build progress ".to_owned()
        };
        frame.render_widget(
            Paragraph::new(body)
                .block(Block::bordered().title(title))
                .wrap(Wrap { trim: false }),
            content,
        );
    } else {
        let inbox = screen.view == View::Inbox;
        let specs = screen.view == View::Specs;
        let rows = screen.view.rows(&screen.snapshot.data);
        let split = content.width >= SPLIT_WIDTH;
        let [list_area, detail_area] = if split {
            Layout::horizontal([Constraint::Percentage(36), Constraint::Fill(1)]).areas(content)
        } else {
            [content, content]
        };
        if split || !screen.narrow_preview {
            let title = match screen.view {
                View::Inbox if rows.len() == 1 => " Needs you · 1 decision ".to_owned(),
                View::Inbox if !rows.is_empty() => {
                    format!(" Needs you · {} decisions ", rows.len())
                }
                View::Inbox => " Needs you ".to_owned(),
                View::Specs => " Draft specs ".to_owned(),
                View::Builds => " Active builds ".to_owned(),
                View::Catalog(catalog, ref project) => match project {
                    Some(project) => format!(" {} · {} ", catalog.title(), project.name),
                    None => format!(" {} ", catalog.title()),
                },
                _ => " History ".to_owned(),
            };
            if rows.is_empty() {
                let msg = match (
                    screen.snapshot.data.is_null(),
                    screen.snapshot.error.is_some(),
                    inbox,
                ) {
                    (true, false, _) => "Loading…",
                    (_, true, _) => "No items confirmed. Try refreshing.",
                    (_, _, true) => "Nothing is waiting for you.",
                    (_, _, false) if specs => "No draft specs. Press n to create one.",
                    (_, _, false) => match &screen.view {
                        View::Catalog(catalog, project) => catalog.empty(project.as_ref()),
                        _ => "No builds in this view.",
                    },
                };
                frame.render_widget(
                    Paragraph::new(msg).block(Block::bordered().title(title)),
                    list_area,
                );
            } else {
                let items = rows.iter().map(|row| {
                    if inbox {
                        ListItem::new(vec![
                            preview::inbox_title(row).into(),
                            preview::inbox_subject(row).into(),
                        ])
                    } else if let View::Catalog(catalog, _) = screen.view {
                        ListItem::new(catalog.label(row).map(Line::from).to_vec())
                    } else if specs {
                        ListItem::new(field(row, "prose_preview", "Untitled spec"))
                    } else {
                        ListItem::new(vec![
                            field(row, "title", "Untitled build").into(),
                            preview::build_state(row).into(),
                        ])
                    }
                });
                frame.render_stateful_widget(
                    List::new(items)
                        .block(Block::bordered().title(title))
                        .highlight_symbol("> ")
                        .highlight_style(active.remove_modifier(Modifier::UNDERLINED)),
                    list_area,
                    &mut screen.snapshot.selected,
                );
            }
        }
        if split || screen.narrow_preview {
            let row = screen.row();
            let body = if row.is_null() {
                "Select an item to preview it.".to_owned()
            } else if inbox {
                preview::inbox_preview(row)
            } else if let View::Catalog(catalog, _) = screen.view {
                catalog.preview(row, &screen.snapshot.data)
            } else if specs {
                format!(
                    "{}\n\nRevision {}   e Edit spec",
                    field(row, "prose_preview", "Untitled spec"),
                    row["revision"]
                        .as_u64()
                        .map_or("unknown".to_owned(), |revision| revision.to_string())
                )
            } else {
                preview::build_preview(row)
            };
            frame.render_widget(
                Paragraph::new(body)
                    .block(Block::bordered().title(" Preview "))
                    .wrap(Wrap { trim: true }),
                detail_area,
            );
        }
    }

    if let Some(query) = &screen.search {
        frame.render_widget(
            Paragraph::new(format!("/ {query}   Enter Done   Esc Close")).wrap(Wrap { trim: true }),
            footer,
        );
        return;
    }
    let action = if screen.view == View::Specs {
        if screen.draft_retry.is_some() {
            "n/e Resume draft   x Save unsaved text locally".into()
        } else if screen.row().is_null() {
            "n New spec".into()
        } else {
            "n New spec   e Edit spec".into()
        }
    } else if matches!(screen.view, View::Build(_))
        || (screen.view == View::Builds && !screen.row().is_null())
    {
        if screen.snapshot.data["run"]["receipt"].is_object() {
            "o Signed receipt".into()
        } else {
            "u Autopilot   a Review plan and price   g Start in panel".into()
        }
    } else if screen.view == View::Inbox && decision::can_follow(screen.row()) {
        "a Review decision   o Open panel".to_owned()
    } else if screen.view == View::Inbox && !screen.row().is_null() {
        format!("o {}", preview::inbox_title(screen.row()))
    } else if let View::Catalog(catalog, project) = &screen.view {
        match catalog {
            Catalog::Repositories if Catalog::project(screen.row()).is_some() => {
                "n New repository   p Proposals   l Stacks   c Checks   o Open panel".into()
            }
            Catalog::Proposals | Catalog::Checks | Catalog::Stacks if project.is_none() => {
                "t Repositories".into()
            }
            Catalog::Repositories => "n New repository   o Open panel".into(),
            Catalog::Proposals if screen.row().is_null() => "n New proposal".into(),
            Catalog::Proposals if screen.row()["status"] == "landed" => {
                "o Signed receipt   n New proposal".into()
            }
            Catalog::Proposals if screen.row()["status"] == "ready_for_approval" => {
                "a Approve and merge   g Check results   n New proposal".into()
            }
            Catalog::Proposals => "g Run or review checks   n New proposal".into(),
            Catalog::Candidates if !screen.row().is_null() => {
                "a Propose candidate   Esc Back".into()
            }
            _ => "o Open panel".into(),
        }
    } else if !screen.row().is_null() {
        format!("o {}", links::run_action_label(screen.row()))
    } else {
        String::new()
    };
    let select = if screen.view.rows(&screen.snapshot.data).len() > 1 {
        "↑↓ Select   "
    } else {
        ""
    };
    let help = if matches!(screen.view, View::Build(_)) {
        "Esc Back   d Toggle technical   ? Help   q Quit"
    } else if content.width < SPLIT_WIDTH && screen.narrow_preview {
        "Esc List   y Link   ? Help   q Quit"
    } else if content.width < SPLIT_WIDTH {
        "Enter Preview   ? Help   q Quit"
    } else if matches!(screen.view, View::Inbox | View::Specs | View::Catalog(..)) {
        "/ Find   y Link   ? Help   q Quit"
    } else {
        "Enter Follow   d Technical   / Find   ? Help   q Quit"
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                action,
                Style::default().fg(LIME).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("   {select}{help}")),
        ]))
        .wrap(Wrap { trim: false }),
        footer,
    );
    let msg = screen
        .snapshot
        .error
        .as_deref()
        .or(screen.slow.then_some("Dengel is taking longer than usual."))
        .or((screen.snapshot.data["truncated"] == true)
            .then_some("Dengel returned a partial branch list."));
    let remaining = ratatui::layout::Rect {
        y: footer.y.saturating_add(1),
        height: footer.height.saturating_sub(1),
        ..footer
    };
    let lines = screen
        .review_status
        .as_deref()
        .into_iter()
        .chain(msg)
        .map(str::to_owned)
        .chain(
            screen
                .review_link
                .as_ref()
                .or(screen.link.as_ref())
                .iter()
                .map(|url| url.to_string()),
        )
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), remaining);
}

fn build_text(data: &Value, activity_rows: usize) -> String {
    let run = &data["run"];
    if run.is_null() {
        return if data.is_null() {
            "Loading build..."
        } else {
            "Build unavailable."
        }
        .into();
    }
    let summary = &data["summary"];
    let credit = |cents: &Value| {
        cents
            .as_u64()
            .map(|cents| format!("{}.{:01}", cents / 10, cents % 10))
    };
    let spent = match credit(&summary["spent_eur_cents"]) {
        Some(value)
            if summary["unmeasured_spend"]
                .as_array()
                .is_some_and(|a| !a.is_empty()) =>
        {
            format!("at least {value} credits (usage incomplete)")
        }
        Some(value) => format!("{value} credits"),
        None => "unknown".into(),
    };
    let approved = run["quotes"].as_array().and_then(|quotes| {
        quotes.iter().find(|quote| {
            !run["active_quote_version"].is_null()
                && quote["version"] == run["active_quote_version"]
                && quote["status"] == "approved"
        })
    });
    let cap = match approved {
        Some(quote) => credit(&quote["hard_caps"]["money_eur_cents"])
            .map(|amount| format!("{amount} credits"))
            .unwrap_or_else(|| "unknown".into()),
        None => "no approved quote".into(),
    };
    let mut body = format!(
        "{}\nStage: {}   Status: {}   Verdict: {}\nStep: {}\nTotal spend: {spent}   Approved execution cap: {cap}\n",
        field(run, "title", "Build"),
        field(run, "lifecycle", "unknown"),
        field(run, "disposition", "unknown").replace('_', " "),
        field(run, "verdict", "unknown").replace('_', " "),
        field(run, "active_node", "—"),
    );
    if let Some(action) = run["current_human_action"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        body.push_str(&format!(
            "Waiting for: {}\n",
            field(run, "current_human_action", action)
        ));
    }
    body.push_str("\nRecent activity (newest first)\n");
    if let Some(rows) = run["activity"].as_array() {
        for row in rows.iter().rev().take(activity_rows) {
            body.push_str(&format!(
                "{}  {}\n",
                field(row, "at", ""),
                field(row, "summary", "")
            ));
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_an_approved_quote_displays_an_execution_cap() {
        let data = json!({
            "run": {"active_quote_version": {"version":1},
                    "quotes":[{"version":{"version":1},"status":"expired",
                              "hard_caps":{"money_eur_cents":20}}]},
            "summary":{"spent_eur_cents":7,"cap_eur_cents":50,"unmeasured_spend":["attempt_1"]}
        });
        let body = build_text(&data, 1);
        assert!(body.contains("at least 0.7 credits (usage incomplete)"));
        assert!(body.contains("Approved execution cap: no approved quote"));
        let mut approved = data;
        approved["run"]["quotes"][0]["status"] = json!("approved");
        assert!(build_text(&approved, 1).contains("Approved execution cap: 2.0 credits"));
    }
}
