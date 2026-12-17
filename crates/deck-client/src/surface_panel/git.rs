//! Git tabs share repository identity. Navigation and drafts are local.
use crate::{file_ops::Peer, grid_view, home::style};
use anyhow::{bail, ensure};
use deck_protocol::{
    SurfaceIcon, SurfaceId, SurfaceKind,
    control::{Command, Link, Machine, Reply},
    git::{Change, Commit, File, Range, Request, Status, View},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    diff::{Diff, DiffFile, DiffMode, DiffState},
    h_flex,
    input::{Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px,
};

pub(super) struct Repository {
    peer: Peer,
    project: String,
    surface: SurfaceId,
    status: Status,
    machine: Machine,
    history: Option<Vec<Commit>>,
    detail: Option<Commit>,
    base: Option<String>,
    comparison: Option<(Range, Vec<File>)>,
    patch: Entity<DiffState>,
    file: Option<(Range, String)>,
    mode: Option<DiffMode>,
    committed: Option<String>,
    draft: Entity<TextareaState>,
    review: Option<(Change, String)>,
    delegate: Option<Handoff>,
    recipient: Option<SurfaceId>,
    receipt: Option<deck_protocol::control::Message>,
    prompt: Entity<TextareaState>,
    busy: bool,
    dirty: bool,
    scheduled: bool,
    width: Option<gpui_kit::Pixels>,
    notice: String,
    list: ScrollHandle,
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
fn graph(prefix: &str) -> gpui_kit::Div {
    if prefix.trim() == "*" {
        return div()
            .relative()
            .h_full()
            .w(px(14.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .absolute()
                    .h_full()
                    .w(px(1.))
                    .bg(style::accent().opacity(0.55)),
            )
            .child(div().size(px(7.)).rounded_full().bg(style::accent()));
    }
    div()
        .font_family(grid_view::font_family())
        .text_color(style::accent())
        .child(prefix.replace('*', "●").replace('|', "│"))
}

fn button(id: &'static str) -> Button {
    Button::new(id).small().ghost().label(id)
}

impl Repository {
    pub(super) fn reconnect(&mut self, peer: Peer, cx: &mut Context<'_, Self>) {
        self.peer = peer;
        self.request(Request::Status, cx);
    }

    pub(super) fn new(
        peer: Peer,
        project: String,
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut view = Self {
            peer,
            project,
            surface,
            status: Status::default(),
            machine: Machine::default(),
            history: None,
            detail: None,
            base: None,
            comparison: None,
            patch: cx.new(|cx| DiffState::new([], cx)),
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
            dirty: false,
            scheduled: false,
            width: None,
            notice: String::new(),
            list: ScrollHandle::new(),
        };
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
        view.request(Request::Status, cx);
        view
    }

    pub(super) fn changed(&mut self, cx: &mut Context<'_, Self>) {
        if !self.dirty {
            self.dirty = true;
            cx.notify();
        }
    }
    fn refresh_if_visible(&mut self, cx: &mut Context<'_, Self>) {
        if !self.dirty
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
                if this.dirty && !this.busy && this.review.is_none() && this.recipient.is_none() {
                    let notice = std::mem::take(&mut this.notice);
                    this.request(Request::Status, cx);
                    this.notice = notice;
                }
            });
        })
        .detach();
    }

    fn request(&mut self, request: Request, cx: &mut Context<'_, Self>) {
        if self.busy {
            return;
        }
        if matches!(request, Request::Status) {
            self.dirty = false;
        }
        self.busy = true;
        self.notice.clear();
        self.review = None;
        let peer = self.peer.clone();
        let surface = self.surface;
        cx.notify();
        cx.spawn(async move |this, cx| {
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
                this.busy = false;
                cx.notify();
                match result {
                    Err(error) => this.notice = format!("{error:#}"),
                    Ok((request, view, machine)) => {
                        if let Some(machine) = machine {
                            this.machine = machine;
                        }
                        this.accept(request, view, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn accept(&mut self, request: Request, view: View, cx: &mut Context<'_, Self>) {
        match view {
            View::Status(state) => {
                if self.delegate.as_ref().is_some_and(|d| !d.matches(&state)) {
                    self.delegate = None;
                    self.recipient = None;
                    self.notice =
                        "Repository changed. Check the branch before asking for a rebase.".into();
                }
                if self.status.revision != state.revision {
                    self.recipient = None;
                    if self
                        .file
                        .as_ref()
                        .is_some_and(|(range, _)| !matches!(range, Range::Trees { .. }))
                    {
                        self.file = None;
                    }
                }
                self.status = *state;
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
                self.request(Request::Status, cx);
                if show_message {
                    self.notice = message;
                }
            }
            View::History(commits) => {
                if matches!(request, Request::History(0)) {
                    self.history = Some(Vec::new());
                    self.list = ScrollHandle::new();
                }
                self.history.get_or_insert_with(Vec::new).extend(commits);
            }
            View::Commit(commit) => {
                self.file = None;
                let base = self.base.take().or_else(|| commit.parents.first().cloned());
                let head = commit.id.clone();
                self.comparison = None;
                self.detail = Some(commit);
                self.request(Request::Compare { base, head }, cx);
            }
            View::Comparison(files) => {
                if let Request::Compare { base, head } = request {
                    self.file = None;
                    self.comparison = Some((Range::Trees { base, head }, files));
                }
            }
            View::Diff(patch) => {
                if let Request::Diff { range, path, .. } = request {
                    self.file = None;
                    match DiffFile::parse(&patch) {
                        Ok(files) if !files.is_empty() => {
                            self.patch
                                .update(cx, |state, cx| state.set_files(files, cx));
                            self.file = Some((range, path));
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
                Ok((peer, id)) => crate::route(peer, id, cx),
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
        let mut row = h_flex().gap_2();
        if agents.is_empty() {
            for name in ["codex", "claude"] {
                row = row.child(button(name).on_click(cx.listener(move |this, _, _, cx| {
                    this.open(
                        SurfaceKind::Terminal {
                            program: Some(name.into()),
                            arguments: Vec::new(),
                        },
                        cx,
                    );
                })));
            }
        }
        for agent in agents {
            let id = agent.id;
            row = row.child(
                Button::new(("ask", id.0))
                    .small()
                    .label(format!("{}   {}", agent.title, agent.state))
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
        if state.revision.is_empty() {
            return h_flex()
                .px_2()
                .py_1()
                .child("Git")
                .child(div().flex_1())
                .child(
                    button("Refresh")
                        .disabled(self.busy)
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
            .disabled(self.busy)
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
                                    this.review = Some((change.clone(), label.clone()));
                                    cx.notify();
                                });
                            },
                        ));
                    }
                }
                menu
            });
        let mut row = h_flex()
            .border_b_1()
            .border_color(style::border())
            .px_2()
            .py_1()
            .gap_2()
            .child(switch)
            .child(div().text_color(style::muted()).truncate().child(
                state.upstream.as_ref().map_or_else(
                    || "No upstream".to_owned(),
                    |up| {
                        if state.ahead == 0 && state.behind == 0 {
                            up.clone()
                        } else {
                            format!("{up}   {} ahead   {} behind", state.ahead, state.behind)
                        }
                    },
                ),
            ))
            .child(
                style::toggle("Changes", self.history.is_none(), cx)
                    .label("Changes")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.history = None;
                        this.base = None;
                        this.comparison = None;
                        this.detail = None;
                        this.file = None;
                        this.list = ScrollHandle::new();
                        this.request(Request::Status, cx);
                    })),
            )
            .child(
                style::toggle("History", self.history.is_some(), cx)
                    .label("History")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.request(Request::History(0), cx))),
            )
            .child(div().flex_1());
        for (label, operation, icon) in [
            ("Pull", Change::Pull, IconName::ArrowDown),
            ("Push", Change::Push, IconName::ArrowUp),
            ("Sync", Change::Sync, IconName::ArrowDownUp),
        ] {
            row = row.child(
                button(label)
                    .icon(icon)
                    .disabled(self.busy || state.upstream.is_none())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.change(operation.clone(), cx)),
                    ),
            );
        }
        row.child(
            style::icon_button("refresh-git", IconName::RefreshCw, "Refresh repository")
                .loading(self.busy)
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| this.request(Request::Status, cx))),
        )
    }

    fn files(&self, files: &[File], range: &Range, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut list = v_flex();
        for (index, file) in files.iter().enumerate() {
            let (label, op, code) = match range {
                Range::Work | Range::Untracked => {
                    ("Stage", Some(Change::Stage(file.path.clone())), file.work)
                }
                Range::Index => (
                    "Unstage",
                    Some(Change::Unstage(file.path.clone())),
                    file.index,
                ),
                Range::Trees { .. } => ("", None, file.index),
            };
            let path = file.path.clone();
            let request = Request::Diff {
                range: range.clone(),
                path: path.clone(),
                context: 3,
            };
            let label_path = file
                .original
                .as_ref()
                .map_or_else(|| path.clone(), |old| format!("{old} → {path}"));
            let mut row = h_flex()
                .gap_1()
                .rounded_sm()
                .hover(|r| r.bg(style::hover()))
                .child(
                    div()
                        .id(SharedString::from(format!("{range:?}-{index}")))
                        .py_1()
                        .truncate()
                        .flex_1()
                        .cursor_pointer()
                        .child(format!("{code}    {label_path}"))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.request(request.clone(), cx)),
                        ),
                );
            if let Some(operation) = op {
                row = row.child(
                    Button::new(SharedString::from(format!("{label}-{range:?}-{index}")))
                        .icon(if matches!(range, Range::Index) {
                            IconName::Minus
                        } else {
                            IconName::Plus
                        })
                        .tooltip(label)
                        .accessibility_label(label)
                        .small()
                        .ghost()
                        .disabled(self.busy)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.change(operation.clone(), cx)),
                        ),
                );
            }
            list = list.child(row);
        }
        list
    }

    fn changes(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let state = &self.status;
        let mut list = v_flex().px_2().gap_1();
        if let Some(operation) = &state.operation {
            list = list.child(format!("{operation} in progress"));
        }
        for path in &state.unsaved {
            list = list.child(format!("Unsaved in editor   {path}"));
        }
        if !state.modules.is_empty() {
            list = list.child(div().mt_2().text_color(style::accent()).child("Submodules"));
        }
        for module in &state.modules {
            let path = module.path.clone();
            let revisions = format!(
                "{} / {}{}",
                short(&module.recorded),
                module.checked_out.as_deref().map_or("uninitialized", short),
                if module.dirty { " modified" } else { "" }
            );
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("module-{path}")))
                    .py_1()
                    .gap_2()
                    .rounded_sm()
                    .child(div().flex_1().truncate().child(path.clone()))
                    .child(div().text_color(style::muted()).child(revisions))
                    .when(module.checked_out.is_some(), |row| {
                        row.cursor_pointer()
                            .hover(|row| row.bg(style::hover()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open(
                                    SurfaceKind::Git {
                                        module: Some(path.clone()),
                                    },
                                    cx,
                                );
                            }))
                    }),
            );
        }
        for (label, range) in [
            ("Conflicts", Range::Work),
            ("Staged", Range::Index),
            ("Changes", Range::Work),
            ("Untracked", Range::Untracked),
        ] {
            let files: Vec<_> = state
                .files
                .iter()
                .filter(|f| match label {
                    "Conflicts" => f.conflict,
                    "Staged" => !f.conflict && f.index != '.',
                    "Changes" => !f.conflict && !matches!(f.work, '.' | '?'),
                    _ => f.work == '?',
                })
                .cloned()
                .collect();
            if files.is_empty() {
                continue;
            }
            list = list
                .child(
                    div()
                        .mt_2()
                        .text_color(style::accent())
                        .child(format!("{label}   {}", files.len())),
                )
                .child(self.files(&files, &range, cx));
        }
        if !state.revision.is_empty() && state.files.is_empty() {
            list = list.child("Working tree clean");
        }
        list
    }

    fn editor(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut buttons = h_flex().gap_1().flex_wrap();
        for (label, all) in [("Commit staged", false), ("Stage all and commit", true)] {
            let action = Button::new(label).small().label(label);
            let action = if all {
                action.outline()
            } else {
                action.custom(style::primary(cx)).icon(IconName::Check)
            };
            buttons = buttons.child(
                action
                    .disabled(self.busy || !self.status.files.iter().any(|f| all || f.index != '.'))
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
                            this.review = Some((
                                Change::Commit {
                                    all,
                                    message: message.clone(),
                                },
                                format!("{label}\n{message}\n{files}"),
                            ));
                        }
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .p_2()
            .gap_1()
            .child(Textarea::new(&self.draft))
            .child(buttons)
    }

    fn history(&self, commits: &[Commit], cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut list = v_flex().px_2();
        for (index, commit) in commits.iter().enumerate() {
            let id = commit.id.clone();
            let copy = id.clone();
            let peer = self.peer.clone();
            let surface = self.surface;
            let selected = self.detail.as_ref().is_some_and(|c| c.id == id);
            let comparing = self.base.as_ref() == Some(&id);
            list = list.child(
                h_flex()
                    .id(("revision", index))
                    .h(px(26.
                        + 18.
                            * f32::from(
                                u16::try_from(commit.graph.lines().count().saturating_sub(1))
                                    .unwrap_or_default(),
                            )))
                    .flex_none()
                    .gap_2()
                    .px_1()
                    .cursor_pointer()
                    .when(selected || comparing, |row| {
                        row.bg(style::accent().opacity(0.19))
                    })
                    .hover(|row| row.bg(style::hover()))
                    .child(graph(&commit.graph))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(commit.message.clone()),
                    )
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
                                        Ok(View::Commit(c)) => cx.write_to_clipboard(
                                            ClipboardItem::new_string(c.message),
                                        ),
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
            );
        }
        let offset = u32::try_from(commits.len()).unwrap_or(u32::MAX);
        if commits.len().is_multiple_of(60) && !commits.is_empty() {
            list = list.child(button("Older commits").on_click(
                cx.listener(move |this, _, _, cx| this.request(Request::History(offset), cx)),
            ));
        }
        list
    }

    fn right(&self, split: bool, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut panel = v_flex().flex_1().min_w_0().h_full().pl_2();
        if let Some((range, path)) = &self.file {
            let choice = self.mode;
            let weak = cx.entity().downgrade();
            let modes = Button::new("diff-layout")
                .small()
                .outline()
                .label(match choice {
                    None => "Auto",
                    Some(DiffMode::Split) => "Side by side",
                    Some(_) => "Inline",
                })
                .icon(IconName::ChevronDown)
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
                context: 1000,
            };
            let target = self.peer.target();
            let file = crate::file_ops::join(&self.status.root, path);
            let header = h_flex()
                .py_1()
                .pr_2()
                .gap_1()
                .child(
                    style::icon_button("back", IconName::ArrowLeft, "Back").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.file = None;
                            cx.notify();
                        },
                    )),
                )
                .child(div().min_w_0().flex_1().truncate().child(path.clone()))
                .child(
                    style::icon_button("previous", IconName::ArrowUp, "Previous change").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.patch.update(cx, DiffState::previous_change);
                        }),
                    ),
                )
                .child(
                    style::icon_button("next", IconName::ArrowDown, "Next change").on_click(
                        cx.listener(|this, _, _, cx| this.patch.update(cx, DiffState::next_change)),
                    ),
                )
                .child(
                    style::icon_button("context", IconName::ChevronsUpDown, "More context")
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
                            Button::new("compare")
                                .small()
                                .outline()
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
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("message-{}", commit.id)))
                    .max_h(px(225.))
                    .overflow_y_scroll()
                    .child(detail),
            );
            if commit.parents.len() > 1 {
                let mut parents = h_flex();
                for (index, id) in commit.parents.iter().enumerate() {
                    let request = Request::Compare {
                        base: Some(id.clone()),
                        head: commit.id.clone(),
                    };
                    parents = parents.child(
                        Button::new(("parent", index))
                            .label(format!("Parent {}", index + 1))
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.request(request.clone(), cx);
                            })),
                    );
                }
                panel = panel.child(parents);
            }
        }
        if let Some((range, files)) = &self.comparison {
            if let Range::Trees { base, head } = range {
                let mut row = h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(style::border())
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
                        style::icon_button("swap", IconName::ArrowLeftRight, "Swap revisions")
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
            panel = panel.child(
                div()
                    .id("compare-files")
                    .px_2()
                    .overflow_y_scroll()
                    .flex_1()
                    .child(self.files(files, range, cx)),
            );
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
        let width = self.width.unwrap_or(window.viewport_size().width);
        let weak = cx.weak_entity();
        let left = if self.history.is_some() && self.file.is_none() {
            (width * 0.42).clamp(px(280.), px(610.))
        } else {
            (width * 0.34).clamp(px(280.), px(470.))
        };
        let mode = self.mode.unwrap_or_else(|| {
            if width - left > grid_view::cell_size(window, cx).width * 174. {
                DiffMode::Split
            } else {
                DiffMode::Unified
            }
        });
        if self.patch.read(cx).mode() != mode {
            self.patch.update(cx, |state, cx| state.set_mode(mode, cx));
        }
        let list = self
            .history
            .as_ref()
            .map_or_else(|| self.changes(cx), |commits| self.history(commits, cx));
        let sidebar = v_flex()
            .w(left)
            .h_full()
            .border_r_1()
            .border_color(style::border())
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
            .child(style::scrollable("changes", &self.list, list))
            .when(
                self.history.is_none() && !self.status.revision.is_empty(),
                |p| p.child(self.editor(cx)),
            );
        v_flex()
            .size_full()
            .text_sm()
            .bg(style::background())
            .text_color(style::foreground())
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
            )
            .child(self.header(cx))
            .children(self.status.watch_error.clone())
            .when_some(self.receipt.clone(), |p, message| {
                p.child(
                    h_flex().px_2().child(
                        button("Open conversation")
                            .on_click(move |_, _, cx| crate::home::conversation(&message, cx)),
                    ),
                )
            })
            .when(self.busy && self.status.revision.is_empty(), |p| {
                p.child(div().px_2().text_color(style::muted()).child("Working..."))
            })
            .when(!self.notice.is_empty(), |p| {
                p.child(div().px_2().child(self.notice.clone()))
            })
            .when(
                self.delegate
                    .as_ref()
                    .is_some_and(|d| d.matches(&self.status)),
                |p| p.child(self.agents(cx)),
            )
            .when_some(self.review.clone(), |p, (change, text)| {
                p.child(
                    v_flex()
                        .p_2()
                        .bg(style::hover())
                        .child(
                            div()
                                .id("review")
                                .max_h(px(185.))
                                .overflow_y_scroll()
                                .child(text),
                        )
                        .child(
                            h_flex()
                                .child(button("Confirm").on_click(cx.listener(
                                    move |this, _, _, cx| this.change(change.clone(), cx),
                                )))
                                .child(button("Cancel").on_click(cx.listener(|this, _, _, cx| {
                                    this.review = None;
                                    cx.notify();
                                }))),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(sidebar)
                    .child(self.right(mode == DiffMode::Split, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
