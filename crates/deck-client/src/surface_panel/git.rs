//! Git tabs share repository identity. Navigation and drafts are local.
mod rows;

use crate::{file_ops::Peer, grid_view, style};
use anyhow::{bail, ensure};
use deck_protocol::{
    SurfaceIcon, SurfaceId, SurfaceKind,
    control::{Command, Link, Machine, Reply},
    git::{Change, Commit, File, Range, Request, Status, View},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _,
    diff::{Diff, DiffFile, DiffMode, DiffState},
    h_flex,
    input::{Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};

pub(super) struct Repository {
    peer: Peer,
    project: String,
    surface: SurfaceId,
    status: Status,
    machine: Machine,
    changes: Changes,
    history: Option<History>,
    detail: Option<Commit>,
    base: Option<String>,
    comparison: Option<(Range, Vec<File>)>,
    patch: Entity<DiffState>,
    file: Option<(Range, String, Option<String>)>,
    loading: Option<(Navigation, gpui_kit::Task<()>)>,
    mode: Option<DiffMode>,
    committed: Option<String>,
    draft: Entity<TextareaState>,
    review: Option<Review>,
    delegate: Option<Handoff>,
    recipient: Option<SurfaceId>,
    receipt: Option<deck_protocol::control::Message>,
    prompt: Entity<TextareaState>,
    busy: bool,
    refresh: Option<gpui_kit::Task<()>>,
    pending_index: bool,
    watch: Watch,
    scheduled: bool,
    width: Option<gpui_kit::Pixels>,
    notice: String,
    /// Show the whole notice in the right pane. A commit can print a line
    /// per file, hundreds of them, which the notice bar must not hold.
    output: bool,
    output_scroll: gpui_kit::ScrollHandle,
    list: UniformListScrollHandle,
    compared: UniformListScrollHandle,
}

#[cfg(windows)]
impl Repository {
    pub(super) fn visible_diff(&self, cx: &gpui_kit::App) -> Option<String> {
        use gpui_kit::component::diff::DiffSide;
        let (_, path, _) = self.file.as_ref()?;
        let patch = self.patch.read(cx);
        let mut excerpt = super::dictation::pane_filename(path)?.to_owned();
        for side in [DiffSide::Modified, DiffSide::Original] {
            if let Some(top) = patch.top_visible_line(side)
                && let Some(file) = patch.files().iter().find(|file| file.path() == top.path())
                && let Some((_, line)) = file.source_lines().take(4096).find(|(pos, _)| pos == &top)
            {
                excerpt.push('\n');
                excerpt.extend(line.chars().take(512));
            }
        }
        Some(excerpt)
    }
}

// Status uses a separate connection. A reply can arrive after the
// workspace has stopped receiving file change notifications.
#[derive(Debug, PartialEq, Eq)]
enum Watch {
    Current,
    Dirty,
    Disconnected,
}

impl Watch {
    fn dirty(&mut self, state: &mut Status) {
        if *self == Self::Current {
            self.invalidate(state, Self::Dirty);
        }
    }

    fn invalidate(&mut self, state: &mut Status, reason: Self) {
        state.patches.clear();
        *self = reason;
    }

    fn refreshing(&mut self) {
        if *self == Self::Dirty {
            *self = Self::Current;
        }
    }

    fn accept(&self, state: &mut Status) {
        if *self != Self::Current {
            state.patches.clear();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Navigation {
    WorkingTree,
    Cumulative,
    History,
}

impl Navigation {
    fn for_request(request: &Request) -> Option<Self> {
        match request {
            Request::History(_)
            | Request::Commit(_)
            | Request::Compare { .. }
            | Request::Diff {
                range: Range::Trees { .. },
                ..
            } => Some(Self::History),
            Request::Worktree => Some(Self::Cumulative),
            Request::Diff { .. } => Some(Self::WorkingTree),
            Request::Status
            | Request::Overview
            | Request::Apply { .. }
            | Request::OpenDiff { .. } => None,
        }
    }
}

fn invalidates_selection(previous: &Status, next: &Status, dirty: bool) -> bool {
    // A preliminary list has no content hash. Identical names and status
    // codes cannot vouch for an edit made while verification was running.
    if previous.revision.is_empty() {
        return dirty
            || previous.root != next.root
            || previous.head != next.head
            || previous.branch != next.branch
            || previous.files != next.files;
    }
    previous.revision != next.revision
}

#[derive(Default)]
struct History {
    commits: Vec<Commit>,
    rows: Vec<HistoryRow>,
    more: bool,
    // Owned by this list so leaving History cancels an outstanding page
    // without a commit click canceling it (or vice versa).
    page: Option<gpui_kit::Task<()>>,
    page_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum HistoryRow {
    Subject(usize),
    Continuation(String),
}

impl History {
    /// The graph prefix a listed row draws, commit or continuation.
    fn graph_at(&self, index: usize) -> Option<&str> {
        match self.rows.get(index)? {
            HistoryRow::Subject(i) => self.commits.get(*i).map(|commit| commit.graph.as_str()),
            HistoryRow::Continuation(prefix) => Some(prefix),
        }
    }

    fn needs_page(&self, visible_end: usize) -> bool {
        self.more
            && self.page.is_none()
            && self.page_error.is_none()
            && style::near_list_end(visible_end, self.rows.len())
    }

    fn extend(&mut self, commits: Vec<Commit>) {
        self.more = commits.len() == 60;
        for mut commit in commits {
            // Git puts merge connectors before the line with the commit id.
            if let Some((connectors, _)) = commit.graph.rsplit_once('\n') {
                self.rows.extend(
                    connectors
                        .lines()
                        .map(|line| HistoryRow::Continuation(line.to_owned())),
                );
                commit.graph.drain(..=connectors.len());
            }
            self.rows.push(HistoryRow::Subject(self.commits.len()));
            self.commits.push(commit);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ChangeRow {
    Note(String),
    Heading(&'static str),
    Module(usize),
    File(usize, Range),
}

#[derive(Default)]
struct Changes {
    rows: Vec<ChangeRow>,
    staged: bool,
    unstaged: bool,
}

// Index once per status update. Partially staged files have two rows.
fn change_rows(state: &Status) -> Changes {
    group_rows(state, None)
}

fn group_rows(state: &Status, pending: Option<&Change>) -> Changes {
    let mut rows = Vec::new();
    if let Some(operation) = &state.operation {
        rows.push(ChangeRow::Note(format!("{operation} in progress")));
    }
    for path in &state.unsaved {
        rows.push(ChangeRow::Note(format!("Unsaved in editor   {path}")));
    }
    if !state.modules.is_empty() {
        rows.push(ChangeRow::Heading("Submodules"));
        rows.extend((0..state.modules.len()).map(ChangeRow::Module));
    }
    let mut groups = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    // A recreated path can appear as both a staged deletion and an
    // untracked file. Only the pending projection combines those records.
    let mut projected = std::collections::HashSet::new();
    for (index, file) in state.files.iter().enumerate() {
        if matches!(pending, Some(Change::StageAll))
            || matches!(pending, Some(Change::Stage(name)) if name == &file.path)
        {
            if projected.insert(&file.path) {
                groups[1].push(ChangeRow::File(index, Range::Index));
            }
        } else if matches!(pending, Some(Change::Unstage(name)) if name == &file.path) {
            if !projected.insert(&file.path) {
                continue;
            }
            if file.index == 'A' {
                groups[3].push(ChangeRow::File(index, Range::Untracked));
            } else {
                groups[2].push(ChangeRow::File(index, Range::Work));
            }
        } else if file.conflict {
            groups[0].push(ChangeRow::File(index, Range::Work));
        } else if file.work == '?' {
            groups[3].push(ChangeRow::File(index, Range::Untracked));
        } else {
            if file.index != '.' {
                groups[1].push(ChangeRow::File(index, Range::Index));
            }
            if file.work != '.' {
                groups[2].push(ChangeRow::File(index, Range::Work));
            }
        }
    }
    let staged = !groups[1].is_empty();
    let unstaged = !groups[2].is_empty();
    for (name, group) in ["Conflicts", "Staged", "Unstaged", "Untracked"]
        .into_iter()
        .zip(groups)
    {
        if !group.is_empty() {
            rows.push(ChangeRow::Heading(name));
            rows.extend(group);
        }
    }
    if !state.revision.is_empty() && state.files.is_empty() {
        rows.push(ChangeRow::Note("Working tree clean".into()));
    }
    Changes {
        rows,
        staged,
        unstaged,
    }
}

fn line() -> gpui_kit::Div {
    h_flex().w_full().h(px(28.)).pl_2().pr_5().overflow_hidden()
}

fn can_restore(file: &File, range: &Range, status: &Status) -> bool {
    *range == Range::Work
        && !file.conflict
        && matches!(file.work, 'M' | 'D' | 'T')
        && !status.modules.iter().any(|module| module.path == file.path)
}

fn file_status(code: char, conflict: bool) -> gpui_kit::Div {
    let color = if conflict {
        style::error()
    } else {
        match code {
            'M' | 'T' => style::tone(222),
            'A' => style::tone(10),
            'D' | 'U' => style::error(),
            'R' | 'C' => style::accent(),
            _ => style::muted(),
        }
    };
    div()
        .w_4()
        .flex_none()
        .text_center()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(code.to_string())
}

#[derive(Clone)]
struct Review {
    revision: String,
    change: Change,
    text: String,
}

impl Review {
    fn matches(&self, state: &Status) -> bool {
        !self.revision.is_empty() && self.revision == state.revision
    }
}

struct Handoff {
    revision: String,
    sync: bool,
}

impl Handoff {
    fn matches(&self, state: &Status) -> bool {
        self.revision == state.revision && state.ahead > 0 && state.behind > 0
    }
}

fn clear_draft(committed: &mut Option<String>, draft: &str) -> bool {
    // The author may have started the next message while a hook was running.
    committed.take().as_deref() == Some(draft)
}

fn call(link: &mut Link, surface: SurfaceId, request: Request) -> anyhow::Result<View> {
    let Reply::Git(view) = link.call(Command::Git { surface, request })? else {
        bail!("expected Git reply")
    };
    Ok(*view)
}

fn short(id: &str) -> &str {
    id.get(..9).unwrap_or(id)
}
/// Half a lane: `git log --graph` spaces lanes two characters apart.
const GRAPH_COLUMN: f32 = 7.;

/// A stroke across one graph row, in characters across and in fractions of
/// the row's height down (0 the top, 1 the bottom).
type Segment = ((f32, f32), (f32, f32));

fn column(index: usize) -> f32 {
    f32::from(u16::try_from(index).unwrap_or(u16::MAX)) + 0.5
}

fn glyph_at(row: &str, index: Option<usize>) -> Option<char> {
    row.chars().nth(index?)
}

/// Whether a lane in `row` meets `index` on the row's bottom edge.
fn reaches_bottom(row: &str, index: usize) -> bool {
    matches!(glyph_at(row, Some(index)), Some('|' | '*'))
        || glyph_at(row, index.checked_sub(1)) == Some('\\')
        || glyph_at(row, Some(index + 1)) == Some('/')
}

/// Whether a lane in `row` meets `index` on the row's top edge.
fn reaches_top(row: &str, index: usize) -> bool {
    matches!(glyph_at(row, Some(index)), Some('|' | '*'))
        || glyph_at(row, index.checked_sub(1)) == Some('/')
        || glyph_at(row, Some(index + 1)) == Some('\\')
}

/// The strokes one row of `git log --graph` draws, and its commit columns.
/// `|` keeps a lane, `/` and `\` move one a lane over within the row, `_`
/// and `-` carry one across. Every stroke ends on the row's top or bottom
/// edge, so lanes join up between rows. A commit's stems reach only the
/// neighbors its lane continues into: a branch tip has nothing above it.
/// An unloaded row below is assumed to continue the lane.
fn segments(prefix: &str, above: Option<&str>, below: Option<&str>) -> (Vec<Segment>, Vec<usize>) {
    let mut strokes = Vec::new();
    let mut commits = Vec::new();
    for (index, glyph) in prefix.chars().enumerate() {
        let x = column(index);
        match glyph {
            '*' => {
                commits.push(index);
                if above.is_some_and(|row| reaches_bottom(row, index)) {
                    strokes.push(((x, 0.), (x, 0.5)));
                }
                if below.is_none_or(|row| reaches_top(row, index)) {
                    strokes.push(((x, 0.5), (x, 1.)));
                }
            }
            '|' => strokes.push(((x, 0.), (x, 1.))),
            '/' => strokes.push(((x + 1., 0.), (x - 1., 1.))),
            '\\' => strokes.push(((x - 1., 0.), (x + 1., 1.))),
            '_' => strokes.push(((x - 1., 1.), (x + 1., 1.))),
            '-' => strokes.push(((x - 1., 0.5), (x + 1., 0.5))),
            _ => {}
        }
    }
    (strokes, commits)
}

fn graph(prefix: &str, above: Option<&str>, below: Option<&str>) -> gpui_kit::Div {
    let width = prefix.trim_end().chars().count().max(2);
    let (strokes, commits) = segments(prefix, above, below);
    let line = style::accent().opacity(0.55);
    // Vertical lanes are plain boxes, laid out like the dots; only slanted
    // strokes need a path.
    let (vertical, slanted): (Vec<Segment>, Vec<Segment>) = strokes
        .into_iter()
        .partition(|((from, _), (to, _))| (from - to).abs() < f32::EPSILON);
    div()
        .relative()
        .h_full()
        .w(px(column(width) * GRAPH_COLUMN - GRAPH_COLUMN / 2.))
        .flex_none()
        .children(vertical.into_iter().map(move |((x, top), (_, bottom))| {
            div()
                .absolute()
                .left(px(x * GRAPH_COLUMN - 0.75))
                .w(px(1.5))
                .top(gpui_kit::relative(top))
                .h(gpui_kit::relative(bottom - top))
                .bg(line)
        }))
        .child(
            gpui_kit::canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let at = |(x, y): (f32, f32)| {
                        bounds.origin
                            + gpui_kit::point(px(x * GRAPH_COLUMN), bounds.size.height * y)
                    };
                    for (from, to) in &slanted {
                        let mut path = gpui_kit::PathBuilder::stroke(px(1.5));
                        path.move_to(at(*from));
                        path.line_to(at(*to));
                        match path.build() {
                            Ok(shape) => window.paint_path(shape, line),
                            Err(error) => tracing::warn!(?error, "drawing Git history graph"),
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        )
        .children(commits.into_iter().map(|index| {
            div()
                .absolute()
                .top_0()
                .h_full()
                .left(px(column(index) * GRAPH_COLUMN - 3.5))
                .flex()
                .items_center()
                .child(div().size(px(7.)).rounded_full().bg(style::accent()))
        }))
}

use crate::style::button;

impl Repository {
    pub(super) fn reconnect(&mut self, peer: Peer, cx: &mut Context<'_, Self>) {
        self.peer = peer;
        self.watch.invalidate(&mut self.status, Watch::Dirty);
        self.request(Request::Status, cx);
    }

    pub(super) fn disconnected(&mut self, _: &mut Context<'_, Self>) {
        self.watch.invalidate(&mut self.status, Watch::Disconnected);
    }

    pub(super) fn new(
        peer: Peer,
        project: String,
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let patch = cx.new(|cx| DiffState::new([], cx));
        // Tree-sitter finishes on the background executor after the first paint.
        cx.observe(&patch, |_, _, cx| cx.notify()).detach();
        let mut view = Self {
            peer,
            project,
            surface,
            status: Status::default(),
            machine: Machine::default(),
            changes: Changes::default(),
            history: None,
            detail: None,
            base: None,
            comparison: None,
            patch,
            loading: None,
            file: None,
            mode: None,
            committed: None,
            draft: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .rows(3)
                    .placeholder("Commit message")
            }),
            review: None,
            delegate: None,
            recipient: None,
            receipt: None,
            prompt: cx.new(|cx| TextareaState::new(window, cx).rows(6)),
            busy: false,
            refresh: None,
            pending_index: false,
            watch: Watch::Current,
            scheduled: false,
            width: None,
            notice: String::new(),
            output: false,
            output_scroll: gpui_kit::ScrollHandle::new(),
            list: UniformListScrollHandle::new(),
            compared: UniformListScrollHandle::new(),
        };
        #[cfg(windows)]
        super::sotto::field(&view.draft, "Git commit message", window, cx);
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active()
                && this.history.is_none()
                && this.review.is_none()
                && this.recipient.is_none()
                && this.notice.is_empty()
            {
                this.request(Request::Status, cx);
            }
        })
        .detach();
        view.request(Request::Overview, cx);
        view
    }

    pub(super) fn compare_worktree(&mut self, cx: &mut Context<'_, Self>) {
        self.request(Request::Worktree, cx);
    }

    pub(super) fn changed(&mut self, cx: &mut Context<'_, Self>) {
        if self.watch == Watch::Current {
            self.watch.dirty(&mut self.status);
            cx.notify();
        }
    }
    fn refresh_if_visible(&mut self, cx: &mut Context<'_, Self>) {
        if self.watch != Watch::Dirty
            || self.scheduled
            || self.busy
            || self.review.is_some()
            || self.recipient.is_some()
        {
            return;
        }
        self.scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(900))
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.scheduled = false;
                if this.watch == Watch::Dirty
                    && !this.busy
                    && this.review.is_none()
                    && this.recipient.is_none()
                {
                    let notice = std::mem::take(&mut this.notice);
                    this.request(Request::Status, cx);
                    this.notice = notice;
                }
            });
        })
        .detach();
    }

    fn request(&mut self, request: Request, cx: &mut Context<'_, Self>) {
        if let Request::Diff {
            range: Range::Work,
            path,
            context: 3,
            original: None,
        } = &request
            && let Some(patch) = self.status.patches.get(path).cloned()
        {
            self.loading = None;
            self.notice.clear();
            self.review = None;
            self.accept(request, View::Diff(patch), cx);
            cx.notify();
            return;
        }
        let navigation = Navigation::for_request(&request);
        let serial = navigation.is_none();
        let refresh = matches!(request, Request::Status | Request::Overview);
        let mutation = matches!(request, Request::Apply { .. });
        if serial {
            if self.busy || (refresh && self.refresh.is_some()) {
                return;
            }
            self.status.patches.clear();
            if refresh {
                self.watch.refreshing();
            } else {
                // A passive refresh must neither swallow a click nor replace
                // the result of a later mutation. The host rechecks revision.
                if self.refresh.take().is_some() {
                    self.watch.dirty(&mut self.status);
                }
                self.loading = None;
                self.busy = true;
                if let Request::Apply { change, .. } = &request
                    && matches!(
                        change,
                        Change::Stage(_) | Change::Unstage(_) | Change::StageAll
                    )
                {
                    // Move the displayed row on the input frame. Keep the
                    // reviewed files untouched until Git returns its status.
                    self.pending_index = true;
                    self.changes = group_rows(&self.status, Some(change));
                }
            }
        }
        let started = std::time::Instant::now();
        let operation = match &request {
            Request::Status => "status",
            Request::Overview => "overview",
            Request::Diff { .. } => "diff",
            Request::Apply { .. } => "apply",
            Request::OpenDiff { .. } => "Neovim diff",
            _ => "other",
        };
        self.notice.clear();
        self.review = None;
        let peer = self.peer.clone();
        let surface = self.surface;
        cx.notify();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut link = peer.connect()?;
                    let view = call(&mut link, surface, request.clone())?;
                    let machine = if matches!(view, View::Status(_)) {
                        let Reply::Machine(machine) = link.call(Command::Machine)? else {
                            bail!("missing host")
                        };
                        Some(machine)
                    } else {
                        None
                    };
                    Ok::<_, anyhow::Error>((request, view, machine))
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                if refresh {
                    this.refresh = None;
                } else if serial {
                    this.busy = false;
                    if this.pending_index {
                        this.pending_index = false;
                        this.changes = change_rows(&this.status);
                    }
                } else {
                    this.loading = None;
                }
                if deck_protocol::profiling() {
                    tracing::info!(?surface, operation, elapsed = ?started.elapsed(), "Git response");
                }
                cx.notify();
                match result {
                    Err(error) => {
                        this.notice = format!("{error:#}");
                        if mutation {
                            this.watch.dirty(&mut this.status);
                        }
                    }
                    Ok((request, view, machine)) => {
                        if let Some(machine) = machine {
                            this.machine = machine;
                        }
                        this.accept(request, view, cx);
                    }
                }
            });
        });
        if let Some(navigation) = navigation {
            // Only the latest navigation can update the view. Changing tabs
            // or files must also cancel pending commit and comparison replies.
            self.loading = Some((navigation, task));
        } else if refresh {
            self.refresh = Some(task);
        } else {
            task.detach();
        }
    }

    fn accept(&mut self, request: Request, view: View, cx: &mut Context<'_, Self>) {
        match view {
            View::Editor(id) => crate::open_at(self.peer.target(), Some(id), cx),
            View::Status(state) => {
                if self
                    .review
                    .as_ref()
                    .is_some_and(|review| !review.matches(&state))
                {
                    self.review = None;
                    self.notice = "Repository changed. Review the files again.".into();
                }
                if self.delegate.as_ref().is_some_and(|d| !d.matches(&state)) {
                    self.delegate = None;
                    self.recipient = None;
                    self.notice =
                        "Repository changed. Check the branch before asking for a rebase.".into();
                }
                let changed =
                    invalidates_selection(&self.status, &state, self.watch != Watch::Current);
                if changed {
                    if matches!(self.loading, Some((Navigation::WorkingTree, _))) {
                        self.loading = None;
                    }
                    self.recipient = None;
                    if self
                        .file
                        .as_ref()
                        .is_some_and(|(range, ..)| !matches!(range, Range::Trees { .. }))
                    {
                        self.file = None;
                    }
                }
                self.changes = change_rows(&state);
                self.status = *state;
                self.watch.accept(&mut self.status);
                if matches!(request, Request::Overview) && self.status.revision.is_empty() {
                    self.request(Request::Status, cx);
                } else if self.cumulative()
                    && (changed || matches!(request, Request::Status))
                    && self.loading.is_none()
                {
                    self.request(Request::Worktree, cx);
                }
            }
            View::Updated { message, diverged } => {
                self.recipient = None;
                let show_message = !matches!(
                    request,
                    Request::Apply {
                        change: Change::Stage(_) | Change::Unstage(_),
                        ..
                    }
                );
                if let Request::Apply { change, .. } = request {
                    self.delegate = diverged.map(|revision| Handoff {
                        revision,
                        sync: matches!(change, Change::Sync),
                    });
                    if let Change::Commit { message, .. } = change {
                        self.committed = Some(message);
                    }
                }
                self.file = None;
                self.loading = None;
                self.request(Request::Status, cx);
                if show_message {
                    // The right pane is free after a change: show long
                    // output there at once.
                    self.output = message.contains('\n');
                    self.notice = message;
                }
            }
            View::History(commits) => {
                if matches!(request, Request::History(0)) {
                    self.comparison = None;
                    self.file = None;
                    self.history = Some(History::default());
                    self.list = UniformListScrollHandle::new();
                }
                self.history.get_or_insert_default().extend(commits);
            }
            View::Commit(commit) => {
                self.file = None;
                let base = self.base.take().or_else(|| commit.parents.first().cloned());
                let head = commit.id.clone();
                self.comparison = None;
                self.detail = Some(commit);
                self.request(Request::Compare { base, head }, cx);
            }
            View::Worktree { base, files } => {
                if !self.cumulative() {
                    self.file = None;
                    self.base = None;
                    self.history = None;
                    self.detail = None;
                    self.compared = UniformListScrollHandle::new();
                }
                self.comparison = Some((Range::Since(base), files));
            }
            View::Comparison(files) => {
                if let Request::Compare { base, head } = request {
                    self.file = None;
                    self.compared = UniformListScrollHandle::new();
                    self.comparison = Some((Range::Trees { base, head }, files));
                }
            }
            View::Diff(patch) => {
                if let Request::Diff {
                    range,
                    path,
                    original,
                    ..
                } = request
                {
                    self.file = None;
                    match DiffFile::parse(&patch) {
                        Ok(files) if !files.is_empty() => {
                            self.patch
                                .update(cx, |state, cx| state.set_files(files, cx));
                            self.file = Some((range, path, original));
                        }
                        Ok(_) => {
                            self.notice = if patch.is_empty() {
                                "No textual changes".into()
                            } else {
                                patch
                            }
                        }
                        Err(error) => self.notice = format!("Cannot display this diff: {error}"),
                    }
                }
            }
        }
    }
    fn change(&mut self, change: Change, cx: &mut Context<'_, Self>) {
        self.request(
            Request::Apply {
                revision: self.status.revision.clone(),
                change,
            },
            cx,
        );
    }
    fn open(&self, kind: SurfaceKind, cx: &mut Context<'_, Self>) {
        let peer = self.peer.clone();
        let project = self.project.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let Reply::Opened(id) =
                        peer.connect()?.call(Command::Open { project, kind })?
                    else {
                        bail!("no tab")
                    };
                    Ok::<_, anyhow::Error>((peer, id))
                })
                .await;
            let _closed = this.update(cx, |this, cx| match result {
                Ok((peer, id)) => crate::open_at(peer.target(), Some(id), cx),
                Err(error) => {
                    this.notice = format!("{error:#}");
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn ask(&mut self, id: SurfaceId, window: &mut Window, cx: &mut Context<'_, Self>) {
        let status = &self.status;
        let Some(handoff) = self.delegate.as_ref().filter(|d| d.matches(status)) else {
            return;
        };
        let finish = if handoff.sync {
            "Only if checks pass, every conflict is resolved and upstream has not moved, push normally to that upstream. Otherwise stop and report. Never force push."
        } else {
            "Leave the branch unpushed."
        };
        let text = format!(
            "On {} in {}, verify branch {} at {} and its upstream {} at {}. Fetch, stop if either revision has changed, and rebase the local commits onto the upstream. Resolve conflicts preserving both sides' intent. Protect unrelated work and ask if ambiguous. Run relevant checks. {finish} Report HEAD, status and results.",
            self.machine.name,
            status.root,
            status.branch,
            status.head.as_deref().unwrap_or_default(),
            status.upstream.as_deref().unwrap_or_default(),
            status.upstream_id.as_deref().unwrap_or_default()
        );
        self.prompt
            .update(cx, |field, cx| field.set_value(text, window, cx));
        self.receipt = None;
        self.recipient = Some(id);
        cx.notify();
    }

    fn send(&mut self, cx: &mut Context<'_, Self>) {
        let Some(id) = self.recipient.take() else {
            return;
        };
        let text = self.prompt.read(cx).value().to_string();
        let peer = self.peer.clone();
        let revision = self.status.revision.clone();
        let project = self.project.clone();
        let surface = self.surface;
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut link = peer.connect()?;
                    let state = call(&mut link, surface, Request::Status)?;
                    ensure!(
                        matches!(state, View::Status(s) if s.revision == revision),
                        "repository changed, refresh the request"
                    );
                    let Reply::Machine(machine) = link.call(Command::Machine)? else {
                        bail!("missing machine")
                    };
                    ensure!(
                        machine.sessions.iter().any(|s| {
                            s.id == id
                                && s.project.as_ref() == Some(&project)
                                && s.state != "ended"
                                && matches!(s.icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex)
                        }),
                        "agent unavailable"
                    );
                    let Reply::Messages(mut messages) = Link::local()?.call(Command::Send {
                        session: None,
                        to: format!("{}/{}", machine.key, id.0),
                        text,
                    })?
                    else {
                        bail!("expected message receipt")
                    };
                    messages
                        .pop()
                        .ok_or_else(|| anyhow::anyhow!("missing message receipt"))
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(receipt) => {
                        this.delegate = None;
                        this.receipt = Some(receipt);
                        this.notice = "Request sent.".into();
                    }
                    Err(error) => this.notice = format!("{error:#}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn agents(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut panel = v_flex().gap_1().px_3().child("Ask an agent to rebase");
        let mut agents: Vec<_> = self
            .machine
            .sessions
            .iter()
            .filter(|s| {
                s.project.as_ref() == Some(&self.project)
                    && s.state != "ended"
                    && matches!(s.icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex)
            })
            .collect();
        agents.sort_by_key(|s| matches!(s.state.as_str(), "working" | "approval"));
        let mut row = h_flex().gap_2().flex_wrap();
        if agents.is_empty() {
            for (icon, kind) in [
                (SurfaceIcon::Codex, SurfaceKind::Codex),
                (SurfaceIcon::ClaudeCode, SurfaceKind::Claude),
            ] {
                row = row.child(
                    button(crate::assets::application(icon)).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.open(kind.clone(), cx);
                        },
                    )),
                );
            }
        }
        for agent in agents {
            let id = agent.id;
            let name = crate::assets::tab_title(agent.icon, id, &agent.title);
            row = row.child(
                style::action(("ask", id.0))
                    .label(format!("{name}   {}", agent.state))
                    .on_click(cx.listener(move |this, _, window, cx| this.ask(id, window, cx))),
            );
        }
        panel = panel.child(row);
        if self.recipient.is_some() {
            panel = panel.child(Textarea::new(&self.prompt)).child(
                button("Send request")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
            );
        }
        panel
    }

    fn header(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let state = &self.status;
        let weak = cx.entity().downgrade();
        if state.root.is_empty() {
            return h_flex()
                .px_2()
                .py_1()
                .child("Git")
                .child(div().flex_1())
                .child(
                    button("Refresh")
                        .disabled(self.busy || self.refresh.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.request(Request::Status, cx))),
                );
        }
        let branches = state.branches.clone();
        let remotes = state.remotes.clone();
        let switch = button("Switch")
            .icon(IconName::GitBranch)
            .tooltip("Switch branch")
            .label(if state.branch.is_empty() {
                "Branch".into()
            } else {
                state.branch.clone()
            })
            .disabled(self.busy || state.revision.is_empty())
            .dropdown_menu(move |mut menu, _, _| {
                for (remote, names) in [(false, &branches), (true, &remotes)] {
                    for branch in names {
                        let change = Change::Switch {
                            branch: branch.clone(),
                            remote,
                        };
                        let weak = weak.clone();
                        let label = format!("Switch to {branch}");
                        menu = menu.item(PopupMenuItem::new(branch.clone()).on_click(
                            move |_, _, cx| {
                                let _closed = weak.update(cx, |this, cx| {
                                    this.loading = None;
                                    this.review = Some(Review {
                                        revision: this.status.revision.clone(),
                                        change: change.clone(),
                                        text: label.clone(),
                                    });
                                    cx.notify();
                                });
                            },
                        ));
                    }
                }
                menu
            });
        let upstream = state.upstream.as_ref().map(|up| {
            let label = if state.ahead == 0 && state.behind == 0 {
                up.clone()
            } else {
                format!("{up}   {} ahead   {} behind", state.ahead, state.behind)
            };
            div()
                .min_w_0()
                .truncate()
                .text_color(style::muted())
                .child(label)
        });
        let mut row = style::toolbar()
            .child(div().min_w_0().overflow_hidden().child(switch))
            .children(upstream)
            .child(div().flex_1());
        for (label, operation, icon) in [
            ("Pull", Change::Pull, IconName::ArrowDown),
            ("Push", Change::Push, IconName::ArrowUp),
            ("Sync", Change::Sync, IconName::ArrowDownUp),
        ] {
            row = row.child(
                style::icon_button(cx, label, icon, label)
                    .disabled(self.busy || state.revision.is_empty() || state.upstream.is_none())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.change(operation.clone(), cx)),
                    ),
            );
        }
        v_flex()
            .flex_none()
            .child(
                row.child(
                    style::icon_button(
                        cx,
                        "refresh-git",
                        IconName::RefreshCw,
                        "Refresh repository",
                    )
                    .loading(self.busy || self.refresh.is_some())
                    .disabled(self.busy || self.refresh.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.request(Request::Status, cx))),
                ),
            )
            .child(
                style::header()
                    .h(px(34.))
                    .px_2()
                    .gap_4()
                    .child(
                        style::tab("Changes", self.history.is_none() && !self.cumulative())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.history.is_none() && !this.cumulative() {
                                    if this.loading.is_some() {
                                        this.loading = None;
                                        cx.notify();
                                    }
                                    return;
                                }
                                this.history = None;
                                this.base = None;
                                this.comparison = None;
                                this.detail = None;
                                this.loading = None;
                                this.file = None;
                                this.list = UniformListScrollHandle::new();
                                this.request(Request::Status, cx);
                                cx.notify();
                            })),
                    )
                    .when(self.status.secondary, |row| {
                        row.child(
                            style::tab("Worktree", self.cumulative()).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.request(Request::Worktree, cx);
                                },
                            )),
                        )
                    })
                    .child(
                        style::tab("History", self.history.is_some()).on_click(cx.listener(
                            |this, _, _, cx| {
                                if this.history.is_none() {
                                    this.request(Request::History(0), cx);
                                }
                            },
                        )),
                    ),
            )
    }

    fn cumulative(&self) -> bool {
        matches!(self.comparison, Some((Range::Since(_), _)))
    }

    fn file(&self, file: &File, range: &Range, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let (label, op, code) = match range {
            Range::Work | Range::Untracked => {
                ("Stage", Some(Change::Stage(file.path.clone())), file.work)
            }
            Range::Index => (
                "Unstage",
                Some(Change::Unstage(file.path.clone())),
                file.index,
            ),
            Range::Trees { .. } | Range::Since(_) => ("", None, file.index),
        };
        let code = if self.pending_index && code == '.' {
            match range {
                Range::Untracked => '?',
                Range::Index if file.work == '?' => 'A',
                Range::Index => file.work,
                _ => file.index,
            }
        } else {
            code
        };
        let path = file.path.clone();
        let request = Request::Diff {
            range: range.clone(),
            path: path.clone(),
            original: file.original.clone(),
            context: 3,
        };
        let label_path = file
            .original
            .as_ref()
            .map_or_else(|| path.clone(), |old| format!("{old} → {path}"));
        let selected = self
            .file
            .as_ref()
            .is_some_and(|(r, p, _)| r == range && p == &path);
        let diff = request.clone();
        let target = self.peer.target();
        let absolute = crate::file_ops::join(&self.status.root, &path);
        let weak = cx.weak_entity();
        let restore = can_restore(file, range, &self.status);
        let delete = *range == Range::Untracked && !file.conflict;
        let revision = self.status.revision.clone();
        let mut row = h_flex().gap_1().child(
            h_flex()
                .id(SharedString::from(format!("{range:?}-{path}")))
                .px_1()
                .py_1()
                .gap_2()
                .min_w_0()
                .flex_1()
                .map(|row| style::row(row, selected))
                .child(file_status(code, file.conflict))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(label_path.clone()),
                )
                .tooltip(move |window, cx| Tooltip::new(label_path.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| this.request(request.clone(), cx)))
                .context_menu(move |mut menu, _, cx| {
                    let view = weak.clone();
                    let diff = diff.clone();
                    let target = target.clone();
                    let open = absolute.clone();
                    menu = menu
                        .item(PopupMenuItem::new("Open diff").on_click(move |_, _, cx| {
                            let _closed =
                                view.update(cx, |this, cx| this.request(diff.clone(), cx));
                        }))
                        .item(PopupMenuItem::new("Open file").on_click(move |_, _, cx| {
                            crate::edit_at(target.clone(), open.clone(), 1, 1, cx);
                        }))
                        .separator();
                    for (label, value) in [
                        ("Copy path", absolute.clone()),
                        ("Copy relative path", path.clone()),
                    ] {
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                        }));
                    }
                    if (restore || delete)
                        && let Some(view) = weak.upgrade()
                    {
                        let path = path.clone();
                        let revision = revision.clone();
                        let label = if delete {
                            "Delete untracked file…"
                        } else {
                            "Discard changes…"
                        };
                        menu = menu.separator().item(
                            PopupMenuItem::new(label)
                                .disabled(view.read(cx).busy || revision.is_empty())
                                .on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| {
                                        this.confirm_discard(
                                            Some(path.clone()),
                                            delete,
                                            &revision,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    menu
                }),
        );
        let blocked = self.busy || self.status.revision.is_empty();
        if restore {
            row = row.child(self.discard_button(Some(file.path.clone()), blocked, cx));
        }
        if let Some(operation) = op {
            row = row.child(
                style::icon_button(
                    cx,
                    SharedString::from(format!("{label}-{range:?}-{}", file.path)),
                    if matches!(range, Range::Index) {
                        IconName::Minus
                    } else {
                        IconName::Plus
                    },
                    label,
                )
                .disabled(blocked)
                .on_click(cx.listener(move |this, _, _, cx| this.change(operation.clone(), cx))),
            );
        }
        line().child(row.w_full())
    }

    fn load_older(&mut self, cx: &mut Context<'_, Self>) {
        let Some(history) = &mut self.history else {
            return;
        };
        if !history.more || history.page.is_some() {
            return;
        }
        // Merge connectors are display rows, not commits in Git's --skip.
        let Ok(offset) = u32::try_from(history.commits.len()) else {
            history.more = false;
            self.notice = "Too many commits for Git history".into();
            cx.notify();
            return;
        };
        let peer = self.peer.clone();
        let surface = self.surface;
        let started = std::time::Instant::now();
        history.page_error = None;
        cx.notify();
        history.page = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                let View::History(commits) = call(&mut peer.connect()?, surface, Request::History(offset))? else {
                    bail!("expected Git history")
                };
                Ok::<_, anyhow::Error>(commits)
            }).await;
            let _closed = this.update(cx, |this, cx| {
                let Some(history) = &mut this.history else { return };
                history.page = None;
                match result {
                    Ok(commits) => history.extend(commits),
                    Err(error) => history.page_error = Some(format!("{error:#}")),
                }
                if deck_protocol::profiling() {
                    tracing::info!(?surface, offset, elapsed = ?started.elapsed(), "Git history page");
                }
                cx.notify();
            });
        }));
    }

    fn sidebar_row(&self, index: usize, cx: &Context<'_, Self>) -> gpui_kit::Div {
        if let Some(history) = &self.history {
            let above = index.checked_sub(1).and_then(|i| history.graph_at(i));
            let below = history.graph_at(index + 1);
            return match history.rows.get(index) {
                Some(HistoryRow::Subject(i)) => {
                    self.commit_row(&history.commits[*i], above, below, cx)
                }
                // The same inset as a commit row, so lanes line up.
                Some(HistoryRow::Continuation(prefix)) => line().child(
                    h_flex()
                        .size_full()
                        .px_1()
                        .child(graph(prefix, above, below)),
                ),
                None => line()
                    .gap_2()
                    .when_some(history.page_error.as_ref(), |row, error| {
                        row.child(
                            button("Retry")
                                .on_click(cx.listener(|this, _, _, cx| this.load_older(cx))),
                        )
                        .child(div().min_w_0().truncate().child(error.clone()))
                    }),
            };
        }
        match &self.changes.rows[index] {
            ChangeRow::Note(note) => line().pl_3().child(note.clone()),
            ChangeRow::Heading(heading) => line()
                .pl_3()
                .gap_1()
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(*heading),
                )
                .when(
                    *heading == "Unstaged" || (*heading == "Untracked" && !self.changes.unstaged),
                    |line| self.group_actions(line, *heading == "Unstaged", cx),
                ),
            ChangeRow::File(i, range) => self.file(&self.status.files[*i], range, cx),
            ChangeRow::Module(i) => {
                let module = &self.status.modules[*i];
                let path = module.path.clone();
                let revision = module
                    .branch
                    .as_deref()
                    .or_else(|| module.checked_out.as_deref().map(short))
                    .unwrap_or(if self.status.revision.is_empty() {
                        ""
                    } else {
                        "uninitialized"
                    });
                let mut revisions = if module
                    .checked_out
                    .as_ref()
                    .is_some_and(|head| *head != module.recorded)
                {
                    format!("{} → {revision}", short(&module.recorded))
                } else {
                    revision.to_owned()
                };
                if module.dirty {
                    revisions.push_str(" modified");
                }
                line().child(
                    h_flex()
                        .w_full()
                        .id(SharedString::from(format!("module-{path}")))
                        .px_1()
                        .py_1()
                        .gap_2()
                        .rounded_sm()
                        .child(div().flex_1().min_w(px(72.)).truncate().child(path.clone()))
                        .tooltip({
                            let name = path.clone();
                            move |window, cx| Tooltip::new(name.clone()).build(window, cx)
                        })
                        .child(div().truncate().text_color(style::muted()).child(revisions))
                        .when(module.checked_out.is_some(), |row| {
                            style::row(row, false).on_click(cx.listener(move |this, _, _, cx| {
                                this.open(
                                    SurfaceKind::Git {
                                        module: Some(path.clone()),
                                    },
                                    cx,
                                );
                            }))
                        }),
                )
            }
        }
    }

    fn list(&self, comparison: bool, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let (name, handle, count) = if comparison {
            (
                "compare-files",
                &self.compared,
                self.comparison.as_ref().map_or(0, |(_, files)| files.len()),
            )
        } else {
            (
                "changes",
                &self.list,
                self.history
                    .as_ref()
                    .map_or(self.changes.rows.len(), |history| {
                        history.rows.len() + usize::from(history.page_error.is_some())
                    }),
            )
        };
        let list = uniform_list(
            name,
            count,
            cx.processor(move |this, rows: std::ops::Range<usize>, _, cx| {
                if !comparison
                    && this
                        .history
                        .as_ref()
                        .is_some_and(|history| history.needs_page(rows.end))
                {
                    this.load_older(cx);
                }
                rows.filter_map(|i| {
                    if comparison {
                        let (range, files) = this.comparison.as_ref()?;
                        let file = files.get(i)?;
                        Some(this.file(file, range, cx).into_any_element())
                    } else {
                        Some(this.sidebar_row(i, cx).into_any_element())
                    }
                })
                .collect::<Vec<_>>()
            }),
        )
        .track_scroll(handle)
        .size_full();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(list)
            .child(style::scrollbar((name, 0usize), handle))
    }

    fn editor(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut buttons = h_flex().gap_1().flex_wrap();
        for (label, all) in [("Commit staged", false), ("Stage all and commit", true)] {
            let action = if all {
                style::outlined(cx, label)
            } else {
                style::primary(label, cx).icon(IconName::Check)
            }
            .label(label);
            buttons = buttons.child(
                action
                    .disabled(
                        self.busy
                            || if all {
                                self.status.files.is_empty()
                            } else {
                                !self.changes.staged
                            },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let message = this.draft.read(cx).value().to_string();
                        let files = this
                            .status
                            .files
                            .iter()
                            .filter(|f| all || f.index != '.')
                            .map(|f| format!("{}{}   {}", f.index, f.work, f.path))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if files.is_empty() || message.trim().is_empty() {
                            this.notice = "Choose changes and enter a commit message".into();
                        } else {
                            this.loading = None;
                            this.review = Some(Review {
                                revision: this.status.revision.clone(),
                                change: Change::Commit {
                                    all,
                                    message: message.clone(),
                                },
                                text: format!("{label}\n{message}\n{files}"),
                            });
                        }
                        cx.notify();
                    })),
            );
        }
        let editor = v_flex()
            .p_2()
            .gap_2()
            .border_t_1()
            .border_color(style::border());
        #[cfg(windows)]
        let editor = editor.children(super::sotto::inline(self.draft.read(cx), cx));
        editor.child(Textarea::new(&self.draft)).child(buttons)
    }

    fn commit_row(
        &self,
        commit: &Commit,
        above: Option<&str>,
        below: Option<&str>,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        let id = commit.id.clone();
        let copy = id.clone();
        let peer = self.peer.clone();
        let surface = self.surface;
        let selected = self.detail.as_ref().is_some_and(|c| c.id == id);
        let comparing = self.base.as_ref() == Some(&id);
        line().child(
            h_flex()
                .id(SharedString::from(format!("revision-{id}")))
                .size_full()
                .flex_none()
                .gap_2()
                .px_1()
                .map(|row| style::row(row, selected || comparing))
                .child(graph(&commit.graph, above, below))
                .children(rows::decorations(commit, &self.status))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(commit.message.clone()),
                )
                .tooltip({
                    let message = commit.message.clone();
                    move |window, cx| Tooltip::new(message.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !comparing {
                        this.request(Request::Commit(id.clone()), cx);
                    }
                }))
                .context_menu(move |menu, _, _| {
                    let hash = copy.clone();
                    let message = copy.clone();
                    let host = peer.clone();
                    menu.item(PopupMenuItem::new("Copy hash").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(hash.clone()));
                    }))
                    .item(
                        PopupMenuItem::new("Copy message").on_click(move |_, _, cx| {
                            let host = host.clone();
                            let id = message.clone();
                            cx.spawn(async move |cx| {
                                let result = cx
                                    .background_executor()
                                    .spawn(async move {
                                        call(&mut host.connect()?, surface, Request::Commit(id))
                                    })
                                    .await;
                                cx.update(|cx| match result {
                                    Ok(View::Commit(c)) => {
                                        cx.write_to_clipboard(ClipboardItem::new_string(c.message));
                                    }
                                    Err(e) => crate::show_error("Copy message", &e, cx),
                                    Ok(_) => {
                                        tracing::warn!("unexpected commit response");
                                    }
                                });
                            })
                            .detach();
                        }),
                    )
                }),
        )
    }

    /// One line of the latest notice, above both panes. Longer output opens
    /// in the right pane instead, where it can scroll.
    fn notice_bar(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        let first = self.notice.lines().next().unwrap_or_default().to_owned();
        let more = self.notice.contains('\n');
        h_flex()
            .px_2()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(crate::reading::copyable(
                        div().id("git-notice").whitespace_nowrap().child(
                            gpui_kit::base::SelectableText::new("git-notice-text", first),
                        ),
                    )),
            )
            .when(more && !self.showing_output(), |line| {
                line.child(
                    button("Show output").on_click(cx.listener(|this, _, _, cx| {
                        this.output = true;
                        this.file = None;
                        this.comparison = None;
                        cx.notify();
                    })),
                )
            })
    }

    /// Opening a file or a commit's changes takes the right pane back.
    fn showing_output(&self) -> bool {
        self.output
            && self.file.is_none()
            && self.comparison.is_none()
            && self.notice.contains('\n')
    }

    /// The whole notice, selectable, in place of the diff.
    fn output_view(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_2()
            .child(
                style::toolbar()
                    .gap_2()
                    .child(div().flex_1().text_color(style::muted()).child("Output"))
                    .child(
                        style::icon_button(cx, "close-output", IconName::Close, "Close output")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.output = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(style::scrollable(
                "git-output",
                &self.output_scroll,
                crate::reading::copyable(
                    div()
                        .id("git-output-text")
                        .p_2()
                        .pr(style::SCROLL_GUTTER)
                        .font_family(grid_view::font_family())
                        .text_sm()
                        .child(gpui_kit::base::SelectableText::new(
                            "git-output-lines",
                            self.notice.clone(),
                        )),
                ),
            ))
    }

    fn right(&self, split: bool, window: &mut Window, cx: &mut Context<'_, Self>) -> gpui_kit::Div {
        if self.showing_output() {
            return self.output_view(cx);
        }
        let mut panel = v_flex().flex_1().min_w_0().h_full().pl_2();
        if let Some((range, path, original)) = &self.file {
            let choice = self.mode;
            let weak = cx.entity().downgrade();
            let modes = style::selector(cx, "diff-layout")
                .label(match choice {
                    None => "Auto",
                    Some(DiffMode::Split) => "Side by side",
                    Some(_) => "Inline",
                })
                .tooltip(if split { "Side by side" } else { "Inline" })
                .dropdown_menu(move |mut menu, _, _| {
                    for (label, mode) in [
                        ("Auto", None),
                        ("Inline", Some(DiffMode::Unified)),
                        ("Side by side", Some(DiffMode::Split)),
                    ] {
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let _closed = weak.update(cx, |this, cx| {
                                this.mode = mode;
                                cx.notify();
                            });
                        }));
                    }
                    menu
                });
            let context = Request::Diff {
                range: range.clone(),
                path: path.clone(),
                original: original.clone(),
                context: 1000,
            };
            let target = self.peer.target();
            let file = crate::file_ops::join(&self.status.root, path);
            let editor = Request::OpenDiff {
                range: range.clone(),
                path: path.clone(),
                original: original.clone(),
            };
            let label = if matches!(range, Range::Trees { .. } | Range::Index) {
                "Open read-only diff in Neovim"
            } else {
                "Open diff in Neovim"
            };
            let hint = path.clone();
            let header = style::toolbar()
                .child(
                    style::icon_button(cx, "back", IconName::ArrowLeft, "Back").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.file = None;
                            this.loading = None;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    div()
                        .id("diff-name")
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(path.clone())
                        .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
                )
                .child(
                    style::icon_button(cx, "edit-diff", IconName::ExternalLink, label)
                        .disabled(self.busy)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.request(editor.clone(), cx)),
                        ),
                )
                .child(
                    style::icon_button(cx, "previous", IconName::ArrowUp, "Previous change")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.patch.update(cx, DiffState::previous_change);
                        })),
                )
                .child(
                    style::icon_button(cx, "next", IconName::ArrowDown, "Next change").on_click(
                        cx.listener(|this, _, _, cx| this.patch.update(cx, DiffState::next_change)),
                    ),
                )
                .child(
                    style::icon_button(cx, "context", IconName::ChevronsUpDown, "More context")
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.request(context.clone(), cx)),
                        ),
                )
                .child(modes);
            return panel.child(header).child(
                div()
                    .flex_1()
                    .min_h_0()
                    .font_family(grid_view::font_family())
                    .text_size(grid_view::font_size(cx))
                    .child(Diff::new(&self.patch).header_visible(false).on_line_click(
                        move |position, _, _, cx| {
                            crate::edit_at(
                                target.clone(),
                                file.clone(),
                                u32::try_from(position.line()).unwrap_or(u32::MAX),
                                1,
                                cx,
                            );
                        },
                    )),
            );
        }
        if let Some(commit) = &self.detail {
            let stamp =
                jiff::Timestamp::from_second(commit.time)
                    .ok()
                    .map_or_else(String::new, |t| {
                        jiff::tz::TimeZone::system()
                            .to_datetime(t)
                            .strftime("%b %d, %Y   %H:%M")
                            .to_string()
                    });
            let (title, body) = commit
                .message
                .split_once('\n')
                .unwrap_or((&commit.message, ""));
            let base = commit.id.clone();
            let mut detail = v_flex()
                .gap_2()
                .p_2()
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            div()
                                .text_color(style::muted())
                                .child(format!("{}   {stamp}", commit.author)),
                        )
                        .child(div().flex_1())
                        .child(
                            style::outlined(cx, "compare")
                                .icon(IconName::GitCompare)
                                .label("Compare with...")
                                .disabled(self.busy || self.base.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.base = Some(base.clone());
                                    cx.notify();
                                })),
                        ),
                );
            if !commit.refs.is_empty() {
                detail = detail.child(div().text_color(style::accent()).child(commit.refs.clone()));
            }
            if !body.trim().is_empty() {
                detail = detail.child(div().child(body.trim().to_owned()));
            }
            panel = panel.child(style::capped(
                SharedString::from(format!("message-{}", commit.id)),
                px(225.),
                detail,
                window,
                cx,
            ));
            if commit.parents.len() > 1 {
                let mut parents = h_flex();
                for (index, id) in commit.parents.iter().enumerate() {
                    let request = Request::Compare {
                        base: Some(id.clone()),
                        head: commit.id.clone(),
                    };
                    parents = parents.child(
                        style::action(("parent", index))
                            .label(format!("Parent {}", index + 1))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.request(request.clone(), cx);
                            })),
                    );
                }
                panel = panel.child(parents);
            }
        }
        if self.cumulative() {
            panel = panel.child(div().p_3().text_color(style::muted()).child(
                if self.comparison.as_ref().is_some_and(|(_, f)| f.is_empty()) {
                    "No worktree changes"
                } else {
                    "Select a file"
                },
            ));
        } else if let Some((range, files)) = &self.comparison {
            if let Range::Trees { base, head } = range {
                let mut row = style::toolbar()
                    .gap_2()
                    .text_color(style::muted())
                    .child(format!(
                        "{} → {}",
                        base.as_deref().map_or("Empty tree", short),
                        short(head)
                    ));
                if let Some(base) = base {
                    let from = head.clone();
                    let to = base.clone();
                    row = row.child(
                        style::icon_button(cx, "swap", IconName::ArrowLeftRight, "Swap revisions")
                            .disabled(self.busy || self.base.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.busy {
                                    this.base = Some(from.clone());
                                    this.request(Request::Commit(to.clone()), cx);
                                }
                            })),
                    );
                }
                panel = panel.child(
                    row.child(div().flex_1())
                        .child(format!("{} files", files.len())),
                );
            }
            panel = panel.child(self.list(true, cx));
        } else {
            panel = panel.child(div().p_3().text_color(style::muted()).child(
                if self.history.is_some() {
                    "Select a commit"
                } else {
                    "Select a file"
                },
            ));
        }
        panel
    }
}

impl Render for Repository {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.refresh_if_visible(cx);
        if clear_draft(&mut self.committed, &self.draft.read(cx).value()) {
            self.draft
                .update(cx, |draft, cx| draft.set_value("", window, cx));
        }
        let width = window.viewport_size().width;
        let weak = cx.weak_entity();
        let left = if self.history.is_some() && self.file.is_none() {
            (width * 0.42).clamp(px(280.), px(610.))
        } else {
            (width * 0.34).clamp(px(280.), px(470.))
        };
        let mode = self.mode.unwrap_or_else(|| {
            if self.width.unwrap_or(width - left) > grid_view::cell_size(window, cx).width * 174. {
                DiffMode::Split
            } else {
                DiffMode::Unified
            }
        });
        if self.patch.read(cx).mode() != mode {
            self.patch.update(cx, |state, cx| state.set_mode(mode, cx));
        }
        let sidebar = v_flex()
            .w_full()
            .h_full()
            .child(self.header(cx))
            .when(self.base.is_some(), |sidebar| {
                sidebar.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .child(div().flex_1().child("Select another commit"))
                        .child(button("Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.base = None;
                            cx.notify();
                        }))),
                )
            })
            .child(self.list(self.cumulative(), cx))
            .when(
                self.history.is_none() && !self.cumulative() && !self.status.revision.is_empty(),
                |p| p.child(self.editor(cx)),
            );
        let right = self
            .right(mode == DiffMode::Split, window, cx)
            .relative()
            .child(
                gpui_kit::canvas(
                    move |bounds, _, cx| {
                        let _closed = weak.update(cx, |this, cx| {
                            if this.width != Some(bounds.size.width) {
                                this.width = Some(bounds.size.width);
                                cx.notify();
                            }
                        });
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            );
        style::page()
            .children(self.status.watch_error.clone())
            .when_some(self.receipt.clone(), |p, message| {
                p.child(
                    h_flex().px_2().child(
                        button("Open conversation")
                            .on_click(move |_, _, cx| crate::home::conversation(&message, cx)),
                    ),
                )
            })
            .when(
                (self.busy || self.refresh.is_some()) && self.status.root.is_empty(),
                |p| p.child(div().px_2().text_color(style::muted()).child("Working...")),
            )
            .when(!self.notice.is_empty(), |p| p.child(self.notice_bar(cx)))
            .when(
                self.delegate
                    .as_ref()
                    .is_some_and(|d| d.matches(&self.status)),
                |p| p.child(self.agents(cx)),
            )
            .when_some(self.review.clone(), |p, review| {
                p.child(
                    v_flex()
                        .p_2()
                        .bg(style::hover())
                        .child(style::capped(
                            "review",
                            px(185.),
                            crate::reading::copyable(div().id("review-text").child(
                                gpui_kit::base::SelectableText::new(
                                    "review-lines",
                                    review.text.clone(),
                                ),
                            )),
                            window,
                            cx,
                        ))
                        .child(
                            h_flex()
                                .child(button("Confirm").on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        if review.matches(&this.status) {
                                            this.request(
                                                Request::Apply {
                                                    revision: review.revision.clone(),
                                                    change: review.change.clone(),
                                                },
                                                cx,
                                            );
                                        } else {
                                            this.review = None;
                                            this.notice =
                                                "Repository changed. Review the files again."
                                                    .into();
                                            cx.notify();
                                        }
                                    },
                                )))
                                .child(button("Cancel").on_click(cx.listener(|this, _, _, cx| {
                                    this.review = None;
                                    cx.notify();
                                }))),
                        ),
                )
            })
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("git-panels")
                        .child(
                            resizable_panel()
                                .size(left)
                                .size_range(px(255.)..px(4096.))
                                .child(sidebar),
                        )
                        .child(
                            resizable_panel()
                                .size_range(px(250.)..px(16384.))
                                .child(right),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_draws_lanes_that_meet_at_row_edges() {
        // `git log --graph` for a side branch beside main, rejoining it.
        let rows = ["* ", "| * ", "|/  ", "* "];
        let row = |index: usize| {
            segments(
                rows[index],
                index.checked_sub(1).map(|i| rows[i]),
                rows.get(index + 1).copied(),
            )
        };
        // The branch tip starts its lane: a stem below, none above. Main
        // keeps its lane beside it.
        let (tip, commits) = row(1);
        assert_eq!(commits, [2]);
        assert_eq!(tip, [((0.5, 0.), (0.5, 1.)), ((2.5, 0.5), (2.5, 1.))]);
        assert_eq!(row(0).1, [0]);
        // The merge row leaves column 2 at the top and lands on column 0.
        assert_eq!(row(2).0, [((0.5, 0.), (0.5, 1.)), ((2.5, 0.), (0.5, 1.))]);
        // The first loaded row has nothing above; the last may continue.
        assert_eq!(row(0).0, [((0.5, 0.5), (0.5, 1.))]);
        assert_eq!(row(3).0, [((0.5, 0.), (0.5, 0.5)), ((0.5, 0.5), (0.5, 1.))]);
        assert_eq!(segments("|\\  ", None, None).0[1], ((0.5, 0.), (2.5, 1.)));
    }

    #[test]
    fn interrupted_watch_discards_cached_and_in_flight_patches() {
        let mut watch = Watch::Current;
        let mut status = Status::default();
        status.patches.insert("main.cpp".into(), "old".into());
        let mut pending = status.clone();
        watch.invalidate(&mut status, Watch::Disconnected);
        watch.dirty(&mut status);
        assert_eq!(watch, Watch::Disconnected);
        assert!(status.patches.is_empty());
        watch.refreshing();
        watch.accept(&mut pending);
        assert!(pending.patches.is_empty());
        watch.invalidate(&mut status, Watch::Dirty);
        watch.refreshing();
        pending.patches.insert("main.cpp".into(), "new".into());
        watch.accept(&mut pending);
        assert_eq!(pending.patches["main.cpp"], "new");
    }

    #[test]
    fn verification_keeps_only_unchanged_worktree_selections() {
        let overview = Status {
            root: "first".into(),
            branch: "main".into(),
            ..Status::default()
        };
        let mut full = overview.clone();
        full.revision = "verified".into();
        assert!(!invalidates_selection(&overview, &full, false));
        assert!(invalidates_selection(&overview, &full, true));
        full.root = "other".into();
        assert!(invalidates_selection(&overview, &full, false));
        assert_eq!(
            Navigation::for_request(&Request::Commit("old".into())),
            Some(Navigation::History)
        );
        assert_eq!(
            Navigation::for_request(&Request::Diff {
                range: Range::Work,
                path: "changed".into(),
                original: None,
                context: 3
            }),
            Some(Navigation::WorkingTree)
        );
        assert_eq!(Navigation::for_request(&Request::Status), None);
        assert_eq!(
            Navigation::for_request(&Request::Worktree),
            Some(Navigation::Cumulative)
        );
    }

    #[test]
    fn history_aligns_merge_subjects_and_stops_paging_after_an_empty_reply() {
        let mut history = History::default();
        let mut page = vec![
            Commit {
                graph: "* ".into(),
                id: "a".into(),
                parents: Vec::new(),
                author: String::new(),
                time: 0,
                message: String::new(),
                refs: String::new(),
            };
            60
        ];
        page[1].graph = "|\\  \n| * ".into();
        history.extend(page);
        assert_eq!(history.rows[1], HistoryRow::Continuation("|\\  ".into()));
        assert_eq!(history.rows[2], HistoryRow::Subject(1));
        assert_eq!(history.commits[1].graph, "| * ");
        assert!(history.more);
        assert!(!history.needs_page(56));
        assert!(history.needs_page(57));
        history.page_error = Some("offline".into());
        assert!(!history.needs_page(61));
        history.page_error = None;
        history.extend(Vec::new());
        assert!(!history.more);
        assert!(!history.needs_page(61));
        assert_eq!(history.rows.len(), 61);
    }

    #[test]
    fn staged_and_working_rows_target_the_original_file() {
        let file = File {
            path: "source".into(),
            original: None,
            index: 'M',
            work: 'M',
            conflict: false,
        };
        let state = Status {
            files: vec![
                File {
                    path: "new".into(),
                    index: '.',
                    work: '?',
                    ..file.clone()
                },
                file,
            ],
            ..Status::default()
        };
        let Changes { rows, staged, .. } = change_rows(&state);
        assert!(staged);
        assert_eq!(rows[1], ChangeRow::File(1, Range::Index));
        assert_eq!(rows[3], ChangeRow::File(1, Range::Work));
        assert_eq!(rows[5], ChangeRow::File(0, Range::Untracked));
        assert!(can_restore(&state.files[1], &Range::Work, &state));
        assert!(!can_restore(&state.files[1], &Range::Index, &state));
        assert!(!can_restore(&state.files[0], &Range::Untracked, &state));
        let pending = group_rows(&state, Some(&Change::StageAll));
        assert_eq!(pending.rows.len(), 3);
        assert_eq!(pending.rows[1], ChangeRow::File(0, Range::Index));
        assert_eq!(pending.rows[2], ChangeRow::File(1, Range::Index));
        assert_eq!(change_rows(&state).rows, rows);
        let pending = group_rows(&state, Some(&Change::Unstage("source".into())));
        assert!(!pending.staged);
        assert_eq!(pending.rows[1], ChangeRow::File(1, Range::Work));
        let mut recreated = state.clone();
        recreated.files[1].path = "new".into();
        recreated.files[1].index = 'D';
        recreated.files[1].work = '.';
        assert_eq!(
            group_rows(&recreated, Some(&Change::StageAll)).rows.len(),
            2
        );
        let mut unstaged = state;
        unstaged.files[1].index = '.';
        assert!(!change_rows(&unstaged).staged);
    }

    #[test]
    fn confirming_a_review_never_uses_a_new_revision_from_a_passive_refresh() {
        let review = Review {
            revision: "reviewed".into(),
            change: Change::Commit {
                all: true,
                message: "test".into(),
            },
            text: "one file".into(),
        };
        let mut state = Status {
            revision: review.revision.clone(),
            ..Status::default()
        };
        assert!(review.matches(&state));
        state.revision = "unreviewed".into();
        assert!(!review.matches(&state));
    }

    #[test]
    fn delayed_commit_reply_preserves_the_next_draft() {
        let mut committed = Some("first".into());
        assert!(!clear_draft(&mut committed, "next"));
        assert!(!clear_draft(&mut committed, "first"));
        assert!(clear_draft(&mut Some("first".into()), "first"));
    }

    #[test]
    fn sync_authorization_is_bound_to_the_fetched_revision() {
        let request = Handoff {
            revision: "first".into(),
            sync: true,
        };
        let mut state = Status {
            revision: "first".into(),
            ahead: 1,
            behind: 1,
            ..Status::default()
        };
        assert!(request.matches(&state));
        state.revision = "other branch".into();
        assert!(!request.matches(&state));
    }
}
