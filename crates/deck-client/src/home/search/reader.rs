//! Pages from the history index. Layout and selection stay local
//! to the viewer. Never interpret tool output as Markdown or execute it.
use crate::workspace::Target;
use crate::{
    links::{self, resolve},
    reading, style,
};
use deck_protocol::{
    SurfaceIcon,
    archive::{Conversation, Message},
    files::FileCommand,
    live::Phase,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _,
    assets::IconName,
    component::menu::{ContextMenuExt as _, PopupMenuItem},
    component::{Icon, h_flex, text::TextViewState, v_flex},
    div, px,
};
use serde_json::Value;
use std::ops::Range;

mod anchor;
mod archived;
mod autolink;
mod chat;
mod detail;
mod paging;
pub(crate) use paging::{before_live, dialogue, is_work, prefix, trim_overlap};
mod viewed;
use viewed::Viewed;

#[cfg(feature = "test-support")]
mod ui;
#[cfg(feature = "test-support")]
pub(crate) use ui::test_reader;

pub(crate) struct Reader {
    pub(crate) focus: gpui_kit::FocusHandle,
    pub(super) host: String,
    target: Option<Target>,
    pub(crate) page: Conversation,
    blocks: Vec<Block>,
    pictures: crate::pictures::Pictures,
    loading_view: Option<gpui_kit::Task<()>>,
    link_menu: Option<reading::LinkMenu>,
    pub(crate) limited_history: bool,
    paging: paging::Paging,
    anchor: anchor::Anchor,
    working: Option<(Phase, u64)>,
    /// What an idle agent waits for.
    waiting: Option<String>,
    loading: Option<String>,
    streaming: bool,
    pub(super) scroll: reading::PageScroll,
}

struct Block {
    records: Range<usize>,
    activity: Option<String>,
    group_open: bool,
    archived: Option<archived::State>,
    tool: ToolKind,
    chat: Option<chat::Exchange>,
    detail: Option<detail::Detail>,
    view: Option<Viewed>,
    text: Option<Entity<TextViewState>>,
}

// The index stores call names and inputs, but no call IDs. Concurrent
// outputs cannot reliably be matched to calls. Keep their original order.
fn invocation(text: &str) -> Option<(&str, &str)> {
    let (name, input) = text.split_once(' ')?;
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
    {
        return None;
    }
    (input.starts_with('{')
        || (matches!(name, "apply_patch" | "functions.apply_patch")
            && input.starts_with("*** Begin Patch")))
    .then_some((name, input))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    Chat,
    Command,
    Edit,
    Delegate,
    ViewImage,
    Other,
}

fn tool_kind(icon: SurfaceIcon, name: &str) -> ToolKind {
    match (icon, name) {
        (SurfaceIcon::ClaudeCode, "Agent" | "Task")
        | (SurfaceIcon::Codex, "spawn_agent" | "multi_agent_v1.spawn_agent") => ToolKind::Delegate,
        (SurfaceIcon::ClaudeCode, "Bash" | "PowerShell")
        | (SurfaceIcon::Codex, "exec_command" | "functions.exec_command") => ToolKind::Command,
        (SurfaceIcon::ClaudeCode, "Edit" | "Write" | "NotebookEdit")
        | (SurfaceIcon::Codex, "apply_patch" | "functions.apply_patch") => ToolKind::Edit,
        (SurfaceIcon::Codex, "view_image" | "functions.view_image") => ToolKind::ViewImage,
        _ => ToolKind::Other,
    }
}

fn activity(icon: SurfaceIcon, messages: &[Message]) -> String {
    let mut calls = messages.iter().filter_map(|m| invocation(&m.text));
    let Some((name, input)) = calls.next() else {
        return "Tool output".into();
    };
    let count = calls.count() + 1;
    if count > 1 {
        return format!("{count} tool calls");
    }
    let data = serde_json::from_str::<Value>(input).unwrap_or_default();
    if tool_kind(icon, name) == ToolKind::ViewImage {
        // The viewer and the session can use different path separators.
        return data["path"]
            .as_str()
            .and_then(|path| path.rsplit(['/', '\\']).next())
            .filter(|name| !name.is_empty())
            .map_or_else(
                || "Viewed image".into(),
                |name| format!("Viewed {}", name.chars().take(120).collect::<String>()),
            );
    }
    if tool_kind(icon, name) == ToolKind::Delegate {
        for key in ["description", "message", "prompt", "agent_type"] {
            if let Some(value) = data[key].as_str().and_then(|v| v.lines().next()) {
                return format!("Subagent: {}", value.chars().take(120).collect::<String>());
            }
        }
        return "Subagent".into();
    }
    let (verb, field) = match (icon, name) {
        (SurfaceIcon::ClaudeCode, "Read" | "Write" | "Edit") => (name, "file_path"),
        (SurfaceIcon::ClaudeCode, "Bash" | "PowerShell") => ("Run", "command"),
        (SurfaceIcon::Codex, "exec_command" | "functions.exec_command") => ("Run", "cmd"),
        _ => return name.to_owned(),
    };
    data[field]
        .as_str()
        .and_then(|s| s.lines().next())
        .map_or_else(
            || name.to_owned(),
            |value| format!("{verb} {}", value.chars().take(120).collect::<String>()),
        )
}

/// `label` with paths inside the session's `directory` written relative to
/// it: `Edit src/lib.rs` instead of the worktree's whole path, and `.` for
/// the directory itself. Agents write either separator on Windows, so both
/// spellings of the directory match. The label is only for reading; the
/// detail below it keeps the paths as recorded.
fn within<'a>(label: &'a str, directory: &str) -> std::borrow::Cow<'a, str> {
    let directory = directory.trim_end_matches(['/', '\\']);
    if directory.is_empty() {
        return label.into();
    }
    let mut text = std::borrow::Cow::Borrowed(label);
    let spellings = [
        directory.to_owned(),
        directory.replace('\\', "/"),
        directory.replace('/', "\\"),
    ];
    let in_name = |c: char| c.is_alphanumeric() || "-_.".contains(c);
    for spelling in &spellings {
        if !text.contains(spelling.as_str()) {
            continue;
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = &*text;
        while let Some(at) = rest.find(spelling.as_str()) {
            let after = &rest[at + spelling.len()..];
            out.push_str(&rest[..at]);
            // The directory's spelling inside a longer path, such as
            // `/mnt/backup/Users/me/repo`, names a different folder.
            let inside_path = out
                .chars()
                .next_back()
                .is_some_and(|c| in_name(c) || c == '/' || c == '\\');
            match after.chars().next() {
                _ if inside_path => {
                    out.push_str(spelling);
                    rest = after;
                }
                Some('/' | '\\') => rest = &after[1..],
                // A longer name that only starts like the directory.
                Some(c) if in_name(c) => {
                    out.push_str(spelling);
                    rest = after;
                }
                _ => {
                    out.push('.');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        text = out.into();
    }
    text
}

// A dynamically sized fence prevents even a patch that contains code
// fences from creating links or active Markdown inside a result.
fn literal(text: &str, language: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(3.max(longest + 1));
    format!("{fence}{language}\n{text}\n{fence}")
}

// Batch::push splits at the last UTF-8 boundary within 8192 bytes.
// The index has no continuation bit, so two separate records meeting
// this exact boundary are indistinguishable from a split message.
fn continuation(previous: &Message, next: &Message) -> bool {
    previous.role == next.role
        && previous.id.checked_add(1) == Some(next.id)
        && previous.text.len() <= 8192
        && next
            .text
            .chars()
            .next()
            .is_some_and(|c| previous.text.len() + c.len_utf8() > 8192)
}

fn details(messages: &[Message]) -> String {
    let mut output = String::new();
    for rows in messages.chunk_by(continuation) {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        // The index uses the same role for both calls and results.
        // Use the shape for highlighting only. Preserve the original bytes.
        let text = prose(rows);
        let language = match invocation(&text) {
            Some(("apply_patch" | "functions.apply_patch", _)) => "diff",
            Some(_) => "json",
            None => "",
        };
        output.push_str(&literal(&text, language));
    }
    output
}

fn record_tool(icon: SurfaceIcon, message: &Message) -> Option<ToolKind> {
    match message.role.as_str() {
        "Command" => Some(ToolKind::Command),
        "File changes" => Some(ToolKind::Edit),
        "Tool" => invocation(&message.text).map(|(name, _)| tool_kind(icon, name)),
        _ => None,
    }
}

const COMMANDS_AND_EDITS: &str = "Ran commands, File changes";

// Live Codex events have typed roles. Claude and archived tool calls
// share the Tool role with their results and continuation records.
fn tool_run(icon: SurfaceIcon, rows: &[Message]) -> (usize, ToolKind, String) {
    // A replay can start with a result whose command has already expired.
    // Count only calls, and never infer a call from typed output.
    let kind = record_tool(icon, &rows[0]);
    let command_run = matches!(kind, None | Some(ToolKind::Command | ToolKind::Edit));
    let first = kind.unwrap_or(ToolKind::Other);
    let mut commands = usize::from(first == ToolKind::Command);
    let mut edits = usize::from(first == ToolKind::Edit);
    let mut end = 1;
    while let Some(next) = rows.get(end) {
        if next.role == "Tool" && continuation(&rows[end - 1], next) {
            end += 1;
            continue;
        }
        match record_tool(icon, next) {
            None if next.role == "Tool" || (command_run && next.role == "Tool output") => {}
            Some(ToolKind::Command) if command_run => commands += 1,
            Some(ToolKind::Edit) if command_run => edits += 1,
            Some(ToolKind::Other) if kind == Some(ToolKind::Other) => {}
            _ => break,
        }
        end += 1;
    }
    let label = match (commands, edits) {
        (1.., 1..) => COMMANDS_AND_EDITS.into(),
        (2.., 0) => "Ran commands".into(),
        (0, 2..) => "File changes".into(),
        (1, 0) if kind.is_none() => "Command".into(),
        (0, 1) if kind.is_none() => "File changes".into(),
        _ if rows[0].role == "Tool" => activity(icon, &rows[..end]),
        _ => rows[0].role.clone(),
    };
    let tool = if commands > 0 {
        ToolKind::Command
    } else if edits > 0 {
        ToolKind::Edit
    } else {
        first
    };
    (end, tool, label)
}

fn blocks(icon: SurfaceIcon, messages: &[Message]) -> Vec<Block> {
    let mut exchanges = chat::exchanges(messages);
    let mut fetch: Option<std::ops::Range<usize>> = None;
    let mut groups = Vec::new();
    let mut start = 0;
    while let Some(message) = messages.get(start) {
        if fetch.as_ref().is_some_and(|range| range.contains(&start)) {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        let mut tool = ToolKind::Other;
        let chat = exchanges.remove(&start);
        let activity = if let Some(exchange) = &chat {
            if exchange.read.is_some() {
                fetch.clone_from(&exchange.read);
            }
            end = exchange.end;
            tool = ToolKind::Chat;
            let caption = deck_protocol::control::inbox_label(&message.text)
                .filter(|caption| caption.starts_with("Received chat from "));
            Some(caption.map_or_else(|| exchange.label(message.role == "You"), str::to_owned))
        } else if message.role == "You"
            && let Some(label) = deck_protocol::control::inbox_label(&message.text)
        {
            tool = ToolKind::Chat;
            Some(label.to_owned())
        } else if matches!(
            message.role.as_str(),
            "Tool" | "Tool output" | "Command" | "File changes"
        ) {
            let mut limit = exchanges
                .range(end..)
                .next()
                .map_or(messages.len(), |(index, _)| *index);
            if let Some(read) = &fetch
                && read.start > start
            {
                limit = limit.min(read.start);
            }
            let (length, kind, label) = tool_run(icon, &messages[start..limit]);
            end = start + length;
            tool = kind;
            Some(label)
        } else if matches!(
            message.role.as_str(),
            "Background command" | "Background agent" | "Background task" | "Subagent"
        ) {
            let summary = message.text.trim().lines().next().unwrap_or_default();
            Some(if summary.is_empty() {
                message.role.clone()
            } else {
                format!(
                    "{}: {}",
                    message.role,
                    summary.chars().take(120).collect::<String>()
                )
            })
        } else if matches!(message.role.as_str(), "Reasoning summary" | "Plan") {
            Some(message.role.clone())
        } else if message.role == deck_protocol::archive::ACTIVITY {
            if message.text == "Ran commands" || message.text == COMMANDS_AND_EDITS {
                tool = ToolKind::Command;
            }
            Some(message.text.clone())
        } else if message.role == "Deck" && message.text == "Context compacted" {
            // Other Deck notices include errors and unsent messages.
            Some(message.text.clone())
        } else {
            while messages.get(end).is_some_and(|next| {
                next.role == message.role
                    && !exchanges.contains_key(&end)
                    && (message.role == "Image"
                        || (message.role == "Agent" && message.id >= 0 && next.id >= 0)
                        || continuation(&messages[end - 1], next))
            }) {
                end += 1;
            }
            None
        };
        let view = if tool == ToolKind::ViewImage {
            Viewed::parse(&message.text)
        } else {
            None
        };
        groups.push(Block {
            chat,
            detail: None,
            records: start..end,
            activity,
            group_open: false,
            archived: None,
            tool,
            view,
            text: None,
        });
        start = end;
    }
    groups
}

// Keep individual disclosures for inspecting a mixed run (especially
// image previews). A homogeneous run already has a single disclosure.
enum Row {
    Group(Range<usize>, bool),
    Block(usize),
}

// A wake marks incoming work. Keep it visible between runs of tools.
fn groupable(block: &Block) -> bool {
    block.activity.is_some() && block.tool != ToolKind::Chat
}

fn visible_rows(blocks: &[Block]) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut start = 0;
    for run in blocks.chunk_by(|a, b| groupable(a) && groupable(b)) {
        let end = start + run.len();
        if run.len() == 1 {
            rows.push(Row::Block(start));
        } else {
            // An already open tool or a History search hit must remain
            // visible if more kinds of work arrive in the same run.
            let open = run.iter().any(|block| block.group_open || block.expanded());
            rows.push(Row::Group(start..end, open));
            if open {
                rows.extend((start..end).map(Row::Block));
            }
        }
        start = end;
    }
    rows
}

fn group_label(blocks: &[Block], messages: &[Message]) -> String {
    let mut labels = Vec::new();
    let images = blocks
        .iter()
        .filter(|b| b.tool == ToolKind::ViewImage)
        .count();
    for block in blocks {
        let first = &messages[block.records.start];
        let label = match block.tool {
            ToolKind::Chat => "Received chat",
            ToolKind::Command => "Ran commands",
            ToolKind::Edit => "File changes",
            ToolKind::Delegate => "Subagents",
            ToolKind::ViewImage if images == 1 => {
                block.activity.as_deref().unwrap_or("Viewed image")
            }
            ToolKind::ViewImage => "Viewed images",
            ToolKind::Other => match first.role.as_str() {
                "Subagent" | "Background agent" => "Subagents",
                "Background command" | "Background task" => "Background tasks",
                "Reasoning summary" => "Reasoning",
                "Plan" => "Plan",
                "Deck" => "Context compacted",
                "Tool output" => continue,
                deck_protocol::archive::ACTIVITY => &first.text,
                _ => "Tools",
            },
        };
        if !labels.contains(&label) {
            labels.push(label);
        }
        if block.tool == ToolKind::Command
            && block.activity.as_deref() == Some(COMMANDS_AND_EDITS)
            && !labels.contains(&"File changes")
        {
            labels.push("File changes");
        }
    }
    labels.join(", ")
}

fn disclosure(id: (&'static str, usize), open: bool) -> gpui_kit::Stateful<gpui_kit::Div> {
    let arrow = if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    h_flex()
        .id(id)
        .text_size(px(12.))
        .gap_1()
        .py(px(2.))
        .cursor_pointer()
        .rounded_sm()
        .hover(|v| v.bg(style::hover()))
        .text_color(style::muted())
        .child(Icon::new(arrow).size_4().flex_none())
}

impl Block {
    fn collapse(&mut self) {
        self.text = None;
        self.detail = None;
        self.archived = None;
        if let Some(view) = &mut self.view {
            view.collapse();
        }
    }

    fn expanded(&self) -> bool {
        self.archived.is_some()
            || self.detail.is_some()
            || self
                .view
                .as_ref()
                .map_or(self.text.is_some(), |v| v.expanded)
    }

    fn expand(&mut self, messages: &[Message], directory: &str, cx: &mut App) {
        let mut rows = &messages[self.records.clone()];
        if rows[0].role == "Image" {
            return;
        }
        if let Some(view) = &mut self.view {
            view.expanded = true;
            // The path has its own link. Preserve any recorded tool output.
            rows = &rows[1..];
            if rows.is_empty() {
                self.text = None;
                return;
            }
        }
        self.detail = if let Some(exchange) = &self.chat {
            Some(detail::Detail::chat(&exchange.lines))
        } else if self.activity.is_some() {
            detail::Detail::changes(rows)
        } else {
            None
        };
        if self.detail.is_some() {
            self.text = None;
            return;
        }
        let source = if self.tool == ToolKind::Chat {
            "No message was recorded for this notification. Check Chat in Home.".to_owned()
        } else if self.activity.is_some() {
            details(rows)
        } else {
            autolink::files(&prose(rows), directory).into_owned()
        };
        if let Some(text) = &self.text {
            // Large Markdown parses asynchronously. Keep the last painted
            // layout while the next revision is being prepared.
            text.update(cx, |state, cx| state.set_text(&source, cx));
        } else {
            self.text = Some(cx.new(|cx| TextViewState::markdown(&source, cx).hit_testable(true)));
        }
    }
}
fn prose(rows: &[Message]) -> String {
    let mut text = String::new();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 && !continuation(&rows[index - 1], row) {
            text.push_str("\n\n");
        }
        text.push_str(&row.text);
    }
    text
}
impl Reader {
    // During a fork, cached negative IDs still belong to the source
    // conversation even after the child starts producing live events.
    fn archive_key(&self, id: i64) -> &str {
        if id < 0
            && let Some(parent) = &self.page.parent
        {
            return parent;
        }
        &self.page.summary.key
    }

    pub(crate) fn new(
        host: String,
        target: Option<Target>,
        page: Conversation,
        reveal: bool,
        cx: &mut App,
    ) -> Self {
        let mut blocks = blocks(page.summary.icon, &page.messages);
        for (index, block) in blocks.iter_mut().enumerate() {
            if block.activity.is_none()
                || index == 0 && reveal && (block.tool != ToolKind::Chat || block.chat.is_some())
            {
                block.expand(&page.messages, &page.summary.directory, cx);
            }
        }
        Self {
            focus: cx.focus_handle(),
            host,
            target,
            page,
            blocks,
            pictures: crate::pictures::Pictures::default(),
            loading_view: None,
            link_menu: None,
            limited_history: false,
            paging: paging::Paging::default(),
            anchor: anchor::Anchor::default(),
            working: None,
            waiting: None,
            loading: None,
            streaming: false,
            scroll: reading::PageScroll::default(),
        }
    }

    #[cfg(windows)]
    pub(crate) fn quote(&self, window: &gpui_kit::Window, cx: &App) -> Option<String> {
        // Offscreen blocks can retain a previous highlight.
        let view = self
            .blocks
            .iter()
            .filter_map(|b| b.text.as_ref())
            .find(|view| view.read(cx).focus_handle().is_focused(window))?;
        let quote = view.read(cx).selected_text();
        (!quote.trim().is_empty()).then_some(quote)
    }

    pub(crate) fn reconnect(&mut self, target: Target, cx: &mut Context<'_, Self>) {
        self.paging.reconnect();
        self.loading_view = None;
        for view in self.blocks.iter_mut().filter_map(|b| b.view.as_mut()) {
            view.reconnect();
        }
        self.target = Some(target);
        self.pictures.reconnect();
        cx.notify();
    }

    pub(crate) fn loading(&mut self, label: Option<String>, cx: &mut Context<'_, Self>) {
        if self.loading != label {
            self.loading = label;
            cx.notify();
        }
    }

    pub(crate) fn working(&mut self, elapsed: Option<(Phase, u64)>, cx: &mut Context<'_, Self>) {
        if self.working != elapsed {
            if self.working.is_none() {
                self.streaming = true;
            }
            self.working = elapsed;
            cx.notify();
        }
    }

    pub(crate) fn waiting(&mut self, label: Option<String>, cx: &mut Context<'_, Self>) {
        if self.waiting != label {
            self.waiting = label;
            cx.notify();
        }
    }

    pub(crate) fn stream(&mut self, mut messages: Vec<Message>, cx: &mut Context<'_, Self>) {
        self.paging.merge_live(
            &self.page,
            &mut messages,
            style::at_bottom(self.scroll.handle()),
        );
        if messages.first().is_some_and(|row| row.id >= 0) {
            self.page.parent = None;
        }
        if self.page.messages == messages {
            return;
        }
        self.streaming = true;
        if !style::at_bottom(self.scroll.handle())
            && let (Some(old), Some(new)) = (self.page.messages.first(), messages.first())
            && old.id != new.id
        {
            if new.id < old.id {
                self.anchor.prepend(old.id);
            } else {
                self.scroll.preserve_on_prefix_change();
            }
        }
        let mut next = blocks(self.page.summary.icon, &messages);
        // Journal eviction shifts indices. Match by stable event sequence
        // so a burst of tools cannot reset every remaining document.
        let mut previous = self.blocks.iter_mut().peekable();
        for block in &mut next {
            let first = &messages[block.records.start];
            while previous
                .peek()
                .is_some_and(|old| self.page.messages[old.records.start].id < first.id)
            {
                previous.next();
            }
            if let Some(old) = previous.next_if(|old| {
                let before = &self.page.messages[old.records.start];
                before.id == first.id
                    && before.role == first.role
                    && old.activity.is_some() == block.activity.is_some()
            }) {
                block.text = old.text.take();
                block.detail = old.detail.take();
                block.group_open = old.group_open;
                block.archived = old.archived.take();
                if block.chat.is_some()
                    && matches!(block.archived, Some(archived::State::Failed { .. }))
                {
                    block.archived = None;
                    block.expand(&messages, &self.page.summary.directory, cx);
                }
                if let (Some(view), Some(previous)) = (&mut block.view, old.view.take())
                    && view.path == previous.path
                {
                    *view = previous;
                }
                if old.chat == block.chat
                    && self.page.messages[old.records.clone()] == messages[block.records.clone()]
                {
                    continue;
                }
                if block.archived.is_none() && (block.expanded() || block.activity.is_none()) {
                    block.expand(&messages, &self.page.summary.directory, cx);
                }
            } else if block.activity.is_none() {
                block.expand(&messages, &self.page.summary.directory, cx);
            }
        }
        self.blocks = next;
        self.page.messages = messages;
        cx.notify();
    }

    fn set_group_open(&mut self, range: Range<usize>, open: bool, cx: &mut Context<'_, Self>) {
        // Keep the disclosure in place while reading details. Resume the
        // bottom check when the next stream update arrives.
        self.streaming = false;
        let Some(run) = self.blocks.get_mut(range) else {
            return;
        };
        for block in run {
            block.group_open = open;
            if !open {
                block.collapse();
            }
        }
        cx.notify();
    }

    fn toggle(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        self.streaming = false;
        let grouped = self.blocks.get(index).is_some_and(groupable)
            && (self.blocks.get(index + 1).is_some_and(groupable)
                || index
                    .checked_sub(1)
                    .and_then(|i| self.blocks.get(i))
                    .is_some_and(groupable));
        if let Some(block) = self.blocks.get_mut(index) {
            if block.expanded() {
                // A single open item can become part of a group when more
                // work arrives. Closing its details should leave the list open.
                block.group_open = grouped;
                block.collapse();
            } else if self.page.messages[block.records.start].role
                == deck_protocol::archive::ACTIVITY
                || (block.tool == ToolKind::Chat
                    && self.target.is_some()
                    && self.page.messages[block.records.start].role == "You"
                    && (block.chat.is_none()
                        || deck_protocol::control::displayed_receipt(
                            &self.page.messages[block.records.start].text,
                        )
                        .is_some()))
            {
                self.load_activity(index, None, cx);
            } else {
                block.expand(&self.page.messages, &self.page.summary.directory, cx);
            }
            cx.notify();
        }
    }
}
impl gpui_kit::Render for Reader {
    fn render(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let mut column = v_flex().w_full().min_w_0().gap_2();
        let mut texts = Vec::new();
        let image_hash = |message: &Message| {
            blake3::Hash::from_hex(&message.text)
                .ok()
                .map(|hash| *hash.as_bytes())
        };
        if let Some(target) = &self.target {
            self.pictures.sync(
                &self.page.summary.key,
                target,
                self.page
                    .messages
                    .iter()
                    .filter(|row| row.role == "Image")
                    .filter_map(image_hash),
                |reader| &mut reader.pictures,
                cx,
            );
        }
        let mut nested_until = 0;
        let mut markers = self.anchor.markers();
        for visible in visible_rows(&self.blocks) {
            let index = match visible {
                Row::Block(index) => index,
                Row::Group(range, open) => {
                    nested_until = range.end;
                    let run = &self.blocks[range.clone()];
                    let label = group_label(run, &self.page.messages);
                    let mut header = disclosure(("work", range.start), open).flex_none();
                    if let Some((offset, view)) = run
                        .iter()
                        .enumerate()
                        .find_map(|(i, b)| b.view.as_ref().map(|v| (i, v)))
                    {
                        header = header.child(view.thumbnail(range.start + offset, self, cx));
                    }
                    column = column.child(
                        markers.track(
                            self.page.messages[run[0].records.start].id,
                            header
                                .child(div().min_w_0().flex_1().truncate().child(label))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_group_open(range.clone(), !open, cx);
                                })),
                        ),
                    );
                    continue;
                }
            };
            let block = &self.blocks[index];
            let message = &self.page.messages[block.records.start];
            let mut row = v_flex().flex_none().w_full().min_w_0().gap_1();
            if index < nested_until {
                row = row.pl_5();
            }
            if message.role == "Image" {
                let mut cards = h_flex().w_full().flex_wrap().gap_1().justify_end();
                for record in &self.page.messages[block.records.clone()] {
                    cards = cards.child(self.pictures.card(image_hash(record).as_ref(), None));
                }
                row = row.child(cards);
            } else if let Some(label) = &block.activity {
                let mut header = disclosure(("activity", index), block.expanded());
                if block.tool == ToolKind::Command {
                    header = header.child(
                        gpui_kit::svg()
                            .size_4()
                            .flex_none()
                            .path(crate::assets::icon_path(SurfaceIcon::Terminal))
                            .text_color(style::muted()),
                    );
                } else if let Some(view) = &block.view {
                    header = header.child(view.thumbnail(index, self, cx));
                } else if block.tool == ToolKind::ViewImage {
                    header = header.child(Icon::new(IconName::Image).size_4().flex_none());
                }
                row =
                    row.child(
                        header
                            .child(
                                div().min_w_0().flex_1().truncate().child(
                                    within(label, &self.page.summary.directory).into_owned(),
                                ),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx))),
                    );
                if let Some(view) = &block.view
                    && view.expanded
                {
                    row = row.child(view.body(index, self, cx));
                }
                if let Some(state) = &block.archived {
                    row = row.children(state.controls(index, cx));
                }
            } else if !matches!(message.role.as_str(), "You" | "Agent") {
                row = row.child(
                    h_flex()
                        .gap_2()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(style::accent())
                        .child(message.role.clone()),
                );
            }
            if let Some(detail) = &block.detail {
                row = row.child(detail.render(index, cx));
            }
            if let Some(text) = &block.text {
                texts.push(text.clone());
                let document = reading::LinkMenu::bind(
                    reading::markdown(text, cx),
                    cx,
                    |reader| &mut reader.link_menu,
                    Self::follow,
                    Self::link_items,
                );
                if message.role == "You" && block.activity.is_none() {
                    let mut bubble = div()
                        .min_w_0()
                        .w_full()
                        .max_w(gpui_kit::relative(0.82))
                        .rounded(px(12.))
                        .bg(style::hover())
                        .px(px(12.))
                        .py(px(7.));
                    // TextView fills its parent. Fit a short prompt to the
                    // font while leaving longer messages to wrap normally.
                    if message.text.len() <= 256 && !message.text.contains('\n') {
                        let run = window.text_style().to_run(message.text.len());
                        let line = window.text_system().shape_line(
                            message.text.clone().into(),
                            px(14.),
                            &[run],
                            None,
                        );
                        bubble = bubble.w(line.width + px(28.));
                    }
                    row = row.child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .child(bubble.child(document)),
                    );
                } else if block.activity.is_some() {
                    row = row.child(
                        div()
                            .ml_2()
                            .pl_3()
                            .border_l_1()
                            .border_color(style::border())
                            .child(document),
                    );
                } else {
                    row = row.child(document);
                }
            }
            column = column.child(markers.track(message.id, row));
        }
        let status = self.loading.clone().or_else(|| {
            self.working.map(|(phase, seconds)| {
                let label = match phase {
                    Phase::Working | Phase::WaitingForResponse => "Working",
                    Phase::Waiting => "Waiting",
                    Phase::Thinking => "Thinking",
                    Phase::Writing => "Writing",
                    Phase::Command => "Running command",
                    Phase::Reading => "Reading file",
                    Phase::Editing => "Editing files",
                    Phase::Searching => "Searching",
                    Phase::Tool => "Using tool",
                    Phase::Agent => "Delegating",
                    Phase::WaitingForAgent => "Waiting for agents",
                    Phase::Compacting => "Compacting context",
                };
                format!("{label} · {} total", elapsed(seconds))
            })
        });
        if let Some(status) = status {
            column = column.child(
                h_flex()
                    .gap_2()
                    .text_color(style::muted())
                    .child(style::spinner())
                    .child(status),
            );
        } else if let Some(waiting) = &self.waiting {
            // No spinner: the agent itself is idle, possibly for hours.
            column = column.child(
                div()
                    .truncate()
                    .text_color(style::muted())
                    .child(waiting.clone()),
            );
        } else if self.blocks.is_empty() {
            column = column.child(
                div()
                    .text_color(style::muted())
                    .child("No indexed messages yet."),
            );
        }
        let focus = self.focus.clone();
        v_flex()
            .id(("transcript", cx.entity_id()))
            .track_focus(&focus)
            .flex_1()
            .min_h_0()
            .min_w_0()
            .children(
                self.streaming
                    .then(|| style::follow_tail(self.scroll.handle())),
            )
            .children(markers.adjust(self.scroll.handle(), &texts))
            .child(self.scroll.view(column.pl_3().pr_6(), texts))
            .child(Self::page_observer(cx))
            .children(self.page_error(cx))
            .children(self.link_menu.as_ref().map(reading::LinkMenu::view))
            .context_menu(move |menu, window, cx| {
                // Match keyboard Copy across Markdown blocks. Capture before
                // the popup takes focus or a streaming update replaces a block.
                if !focus.contains_focused(window, cx) {
                    return menu;
                }
                reading::copy_menu(menu, window, cx)
            })
    }
}

pub(crate) fn elapsed(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
    }
}

/// Open a file linked from a session in `directory` on `target`.
pub(crate) fn open_path(
    target: Option<&Target>,
    directory: &str,
    path: String,
    (line, column): (u32, u32),
    window: &gpui_kit::Window,
    cx: &mut App,
) {
    let machine = crate::folders::machine(target, directory, &path);
    let Some(machine) = machine else {
        let error = if links::owner(&path, directory, cfg!(windows)) == links::Owner::Elsewhere {
            anyhow::anyhow!("{path} is on another machine. Open it there.")
        } else {
            anyhow::anyhow!("Machine is offline")
        };
        crate::show_error("Cannot open file", &error, cx);
        return;
    };
    if deck_protocol::files::Kind::can_download_preview(&path) {
        viewed::open(Some(machine), directory.to_owned(), path, window, cx);
    } else {
        crate::open_file(machine, file_action(path, line, column), cx);
    }
}

fn file_action(path: String, line: u32, column: u32) -> FileCommand {
    if links::is_markdown(&path) {
        // resolve already joined the path using the originating host's separators.
        FileCommand::Preview {
            directory: String::new(),
            path,
        }
    } else {
        FileCommand::Edit { path, line, column }
    }
}

impl Reader {
    fn link_items(&self, url: &str) -> Vec<PopupMenuItem> {
        let directory = &self.page.summary.directory;
        let mut items: Vec<_> = self.edit_link(url).into_iter().collect();
        if let Some(links::Target::Path { path, .. }) = resolve(url, directory) {
            items.extend(crate::folders::menu_items(
                self.target.as_ref(),
                directory,
                &path,
            ));
        }
        items
    }

    fn edit_link(&self, url: &str) -> Option<PopupMenuItem> {
        let links::Target::Path { path, line, column } =
            resolve(url, &self.page.summary.directory)?
        else {
            return None;
        };
        if !links::is_markdown(&path) {
            return None;
        }
        let directory = &self.page.summary.directory;
        let target = crate::folders::machine(self.target.as_ref(), directory, &path);
        Some(
            PopupMenuItem::new("Open in Neovim")
                .disabled(target.is_none())
                .on_click(move |_, _, cx| {
                    if let Some(target) = &target {
                        crate::edit_at(target.clone(), path.clone(), line, column, cx);
                    }
                }),
        )
    }

    fn follow(&mut self, url: &str, window: &mut gpui_kit::Window, cx: &mut Context<'_, Self>) {
        match resolve(url, &self.page.summary.directory) {
            Some(links::Target::Url(value)) => cx.open_url(&value),
            Some(links::Target::Path { path, line, column }) => {
                let directory = &self.page.summary.directory;
                open_path(
                    self.target.as_ref(),
                    directory,
                    path,
                    (line, column),
                    window,
                    cx,
                );
            }
            None => crate::show_error(
                "Unsupported link",
                &anyhow::anyhow!("Expected a web address or file path"),
                cx,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, text: &str) -> Message {
        Message {
            id: 1,
            role: role.into(),
            text: text.into(),
        }
    }

    #[test]
    fn labels_name_paths_inside_the_session_directory_relative_to_it() {
        let worktree = "/Users/me/Developer/anukari-wt-C9MkBS";
        for (label, shown) in [
            (
                "Edit /Users/me/Developer/anukari-wt-C9MkBS/src/tracking/runtime.cc",
                "Edit src/tracking/runtime.cc",
            ),
            (
                "Run cd /Users/me/Developer/anukari-wt-C9MkBS && make",
                "Run cd . && make",
            ),
            (
                "Read /Users/me/Developer/anukari-wt-C9MkBS-old/a.rs",
                "Read /Users/me/Developer/anukari-wt-C9MkBS-old/a.rs",
            ),
            (
                "Read /mnt/backup/Users/me/Developer/anukari-wt-C9MkBS/a.rs",
                "Read /mnt/backup/Users/me/Developer/anukari-wt-C9MkBS/a.rs",
            ),
            (
                "Run diff /Users/me/Developer/anukari-wt-C9MkBS/a.rs /x/Users/me/Developer/anukari-wt-C9MkBS/a.rs",
                "Run diff a.rs /x/Users/me/Developer/anukari-wt-C9MkBS/a.rs",
            ),
            ("Read /tmp/a.rs", "Read /tmp/a.rs"),
        ] {
            assert_eq!(within(label, worktree), shown);
            assert_eq!(within(label, &format!("{worktree}/")), shown);
        }
        assert_eq!(
            within(r"Edit C:/code/deck/src/a.rs", r"C:\code\deck"),
            "Edit src/a.rs"
        );
        assert_eq!(within("Edit /a/b.rs", ""), "Edit /a/b.rs");
    }

    #[test]
    fn confirmed_sends_and_the_following_inbox_survive_old_owners_and_archive_wrappers() {
        let key = "a".repeat(64);
        let sent = format!("{key}:1  GLADOS/39 -> wintermute/19  Test greeting");
        let reply = format!("{key}:2  wintermute/19 -> GLADOS/39  Meow!\nSecond line");
        let wrapped = serde_json::json!({"exit_code":0,"output":format!("{sent}\n")}).to_string();
        for (icon, send, inbox) in [
            (
                SurfaceIcon::Codex,
                "exec text(await tools.exec_command({cmd:'deck send wintermute/19 hello'}))",
                "exec deck status; deck inbox --unread",
            ),
            (
                SurfaceIcon::ClaudeCode,
                r#"Bash {"command":"deck send wintermute/19 hello"}"#,
                r#"Bash {"command":"deck inbox --unread"}"#,
            ),
        ] {
            let rows = [
                message("Command", "git status"),
                message("Tool", send),
                message("Tool", "Script completed\nOutput:"),
                message("Tool", &wrapped),
                message("Agent", "Sent"),
                message("You", &"a".repeat(8192)),
                message("You", deck_protocol::control::INBOX_NOTICE),
                message("Agent", "Checking"),
                message("Tool", inbox),
                message("Tool", &reply),
                message("Agent", "Done"),
            ];
            let rows: Vec<_> = rows
                .into_iter()
                .enumerate()
                .map(|(i, mut m)| {
                    m.id = i64::try_from(i).unwrap();
                    m
                })
                .collect();
            let parts = blocks(icon, &rows);
            let sent = &parts[1];
            assert_eq!(sent.activity.as_deref(), Some("Sent chat to wintermute/19"));
            assert_eq!(sent.chat.as_ref().unwrap().lines[0].text, "Test greeting");
            let wake = parts.iter().find(|part| part.records.start == 6).unwrap();
            assert_eq!(
                wake.activity.as_deref(),
                Some("Received chat from wintermute/19")
            );
            let lines = &wake.chat.as_ref().unwrap().lines;
            assert_eq!(lines[0].text, "Meow!\nSecond line");
            assert_eq!(lines[0].from, "wintermute/19");
            assert!(parts.iter().any(|part| part.records.start == 7));
        }
    }

    #[test]
    fn failed_sends_and_unrelated_inbox_output_are_not_chat_receipts() {
        let rows = [
            message(
                "Command",
                "deck send mac/1 'a -> b'\nfailed\nunknown machine",
            ),
            message("You", deck_protocol::control::INBOX_NOTICE),
            message("You", "What changed?"),
            message(
                "Command",
                &format!(
                    "deck inbox --unread\ncompleted\n{}:1  mac/1 -> pc/2  other",
                    "b".repeat(64)
                ),
            ),
        ];
        assert!(chat::exchanges(&rows).is_empty());
    }

    #[test]
    fn inbox_notices_separate_work_runs_without_hiding_ordinary_prompts() {
        use deck_protocol::control::{INBOX_NOTICE, inbox_prompt};
        let label = "Received chat from Build/deck/mac.lan";
        let messages = [
            message("Command", "deck status"),
            message("You", &format!("{}\n{label}", inbox_prompt(&[7; 32]))),
            message("Command", "deck inbox --unread"),
            message("You", INBOX_NOTICE),
            message("You", &inbox_prompt(&[8; 32])),
            message("You", &format!("{INBOX_NOTICE}\nWhy do I see this?")),
            message("You", &format!("{INBOX_NOTICE}\n{label}")),
            message("Agent", INBOX_NOTICE),
        ];
        for icon in [SurfaceIcon::ClaudeCode, SurfaceIcon::Codex] {
            let parts = blocks(icon, &messages);
            assert_eq!(visible_rows(&parts).len(), messages.len());
            assert_eq!(parts[1].activity.as_deref(), Some(label));
            for part in &parts[3..5] {
                assert_eq!(part.activity.as_deref(), Some("Received chat"));
            }
            assert!(parts[5..].iter().all(|part| part.activity.is_none()));
        }
    }

    #[test]
    fn provider_roles_take_precedence_over_command_text() {
        for icon in [SurfaceIcon::ClaudeCode, SurfaceIcon::Codex] {
            for role in [
                "Command",
                "Background command",
                "Background task",
                "Tool output",
            ] {
                let messages = [message(role, "spawn_agent {}\nAgent {}")];
                let rows = blocks(icon, &messages);
                assert!(rows[0].activity.as_ref().unwrap().starts_with(role));
                assert!(details(&messages).contains("spawn_agent {}\nAgent {}"));
            }
        }
    }

    #[test]
    fn work_between_replies_shares_one_row_but_never_hides_errors_or_attachments() {
        for icon in [SurfaceIcon::Codex, SurfaceIcon::ClaudeCode] {
            let messages = [
                message("Agent", "Investigating."),
                message("Reasoning summary", "Compare results"),
                message("Plan", "Verify"),
                message("Command", "cargo test"),
                message("Tool output", "passed"),
                message("File changes", "layout.rs"),
                message("Tool", "Read {}"),
                message("Deck", "Context compacted"),
                message("Background command", "running"),
                message("Subagent", "Checking"),
                message("Deck", "Unsent message"),
                message("Tool", "Read {}"),
                message("Image", "attachment"),
                message("You", "Check this too"),
                message("Agent", "Done."),
            ];
            let parts = blocks(icon, &messages);
            let rows = visible_rows(&parts);
            assert_eq!(rows.len(), 7);
            let Row::Group(range, false) = &rows[1] else {
                panic!("expected collapsed work")
            };
            let group = &parts[range.clone()];
            let label = group_label(group, &messages);
            assert!(label.contains("Ran commands, File changes"));
            assert!(label.contains("Subagents"));
            assert_eq!(group.first().unwrap().records.start, 1);
            assert_eq!(group.last().unwrap().records.end, 10);
            assert!(parts[range.end].activity.is_none());
        }
    }

    #[test]
    fn tool_results_do_not_split_command_and_edit_runs() {
        let rows = [
            message("Tool output", "prior result"),
            message("Command", "first"),
            message("Tool output", "spawn_agent {}"),
            message("Command", "second"),
            message("Tool output", "waiting"),
            message("Tool output", "done"),
            message("File changes", "src/lib.rs"),
            message("Tool output", "patched"),
            message("Agent", "All done."),
        ];
        let parts = blocks(SurfaceIcon::Codex, &rows);
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0].activity.as_deref(),
            Some("Ran commands, File changes")
        );
        assert_eq!(parts[0].records, 0..8);
        let text = details(&rows[parts[0].records.clone()]);
        let mut rest = text.as_str();
        for record in &rows[..8] {
            rest = rest.split_once(&record.text).unwrap().1;
        }
    }

    #[test]
    fn command_runs_preserve_every_result_and_stop_at_other_activity() {
        for (icon, role, first, second) in [
            (
                SurfaceIcon::Codex,
                "Command",
                "cargo build\ncompleted",
                "cargo test\nfailed",
            ),
            (
                SurfaceIcon::Codex,
                "Tool",
                "exec_command {}",
                "exec_command {}",
            ),
            (SurfaceIcon::ClaudeCode, "Tool", "Bash {}", "PowerShell {}"),
        ] {
            let mut rows = vec![message(role, first)];
            if role == "Tool" {
                rows.push(message("Tool", "first result"));
            }
            rows.push(message(role, second));
            let end = rows.len();
            rows.extend([
                message("Tool", "Read {}"),
                message("Agent", "Explanation"),
                message(role, first),
            ]);
            let parts = blocks(icon, &rows);
            assert_eq!(parts.len(), 4);
            assert_eq!(parts[0].records, 0..end);
            assert_eq!(parts[0].activity.as_deref(), Some("Ran commands"));
            assert!(parts[0].tool == ToolKind::Command && parts[0].text.is_none());
            let expanded = details(&rows[..end]);
            for record in &rows[..end] {
                assert!(expanded.contains(&record.text));
            }
            assert!(parts[1].tool != ToolKind::Command);
            assert!(parts[3].tool == ToolKind::Command);
        }
    }

    #[test]
    fn alternating_edits_and_commands_stay_in_order_between_replies() {
        for (icon, edit, command) in [
            (
                SurfaceIcon::Codex,
                message("File changes", "layout.rs"),
                message("Command", "cargo check"),
            ),
            (
                SurfaceIcon::Codex,
                message("Tool", "apply_patch *** Begin Patch\n*** End Patch"),
                message("Tool", "exec_command {}"),
            ),
            (
                SurfaceIcon::ClaudeCode,
                message("Tool", "Write {}"),
                message("Tool", "Bash {}"),
            ),
        ] {
            let mut rows = vec![edit.clone(), command.clone()];
            if command.role == "Tool" {
                rows.push(message("Tool", "check complete"));
            }
            rows.push(edit.clone());
            let split = rows.len();
            rows.extend([
                message("Agent", "Next step"),
                command,
                edit.clone(),
                message("You", "Continue"),
                edit.clone(),
                edit,
            ]);
            let parts = blocks(icon, &rows);
            assert_eq!(parts.len(), 5);
            assert_eq!(parts[0].records, 0..split);
            assert_eq!(parts[2].records, split + 1..split + 3);
            for part in [&parts[0], &parts[2]] {
                assert_eq!(part.activity.as_deref(), Some("Ran commands, File changes"));
                assert!(part.tool == ToolKind::Command);
                let expanded = details(&rows[part.records.clone()]);
                let mut rest = expanded.as_str();
                for record in &rows[part.records.clone()] {
                    rest = rest.split_once(&record.text).unwrap().1;
                }
            }
            assert_eq!(parts[4].activity.as_deref(), Some("File changes"));
        }
    }

    #[test]
    fn activity_preserves_interleaved_output_and_delegations() {
        for (icon, call) in [
            (
                SurfaceIcon::Codex,
                r#"spawn_agent {"message":"Check audio"}"#,
            ),
            (
                SurfaceIcon::ClaudeCode,
                r#"Agent {"description":"Check audio"}"#,
            ),
        ] {
            let messages = [
                message("You", "Review callbacks"),
                message("Tool", "Read {}"),
                message("Tool", "Bash {}"),
                message("Tool", "first output"),
                message("Tool", call),
                message("Tool", "second output"),
                message("Agent", "Found one issue."),
                message("Agent", "It blocks."),
                message("You", "Fix it"),
            ];
            let parts = blocks(icon, &messages);
            let agent = if icon == SurfaceIcon::ClaudeCode {
                assert_eq!(parts[1].records, 1..2);
                assert_eq!(parts[2].records, 2..4);
                assert!(parts[2].tool == ToolKind::Command);
                3
            } else {
                assert_eq!(parts[1].records, 1..4);
                assert_eq!(parts[1].activity.as_deref(), Some("2 tool calls"));
                2
            };
            assert_eq!(parts.len(), agent + 3);
            assert_eq!(
                parts[agent].activity.as_deref(),
                Some("Subagent: Check audio")
            );
            assert_eq!(parts[agent].records, 4..6);
            assert_eq!(
                prose(&messages[parts[agent + 1].records.clone()]),
                "Found one issue.\n\nIt blocks."
            );
            assert!(parts.iter().all(|block| block.text.is_none()));
        }
    }

    #[test]
    fn image_views_keep_the_originating_path_and_individual_labels() {
        let rows = [
            message("Tool", "Read {}"),
            message(
                "Tool",
                r#"view_image {"path":"C:\\work\\first capture.png"}"#,
            ),
            message("Tool", r#"functions.view_image {"path":"/tmp/second.png"}"#),
            message("Tool", "Read {}"),
        ];
        let parts = blocks(SurfaceIcon::Codex, &rows);
        assert_eq!(parts.len(), 4);
        assert_eq!(
            parts[1].activity.as_deref(),
            Some("Viewed first capture.png")
        );
        assert_eq!(parts[2].activity.as_deref(), Some("Viewed second.png"));
        assert!(details(&rows[parts[2].records.clone()]).contains("/tmp/second.png"));
    }

    #[test]
    fn archive_splits_do_not_change_code_or_copy_text() {
        for role in ["You", "Agent", "Tool"] {
            let mut head = message(role, &"a".repeat(8191));
            let mut tail = message(role, "音\nnext line");
            head.id = 8;
            tail.id = 9;
            let rows = [head, tail];
            let parts = blocks(SurfaceIcon::Codex, &rows);
            assert_eq!(parts.len(), 1);
            let expected = format!("{}音\nnext line", "a".repeat(8191));
            if role == "Tool" {
                assert_eq!(details(&rows), literal(&expected, ""));
            } else {
                assert_eq!(prose(&rows), expected);
            }
        }
    }

    #[test]
    fn tool_output_that_looks_like_an_invocation_stays_literal() {
        let text = r#"Result {"value":1, "value":2}"#;
        assert!(details(&[message("Tool", text)]).contains(text));
    }

    #[test]
    fn output_cannot_close_its_markdown_fence() {
        let tool = message("Tool", "patch\n````\n[Open](file:///hidden)");
        assert_eq!(
            details(&[tool]),
            "`````\npatch\n````\n[Open](file:///hidden)\n`````"
        );
    }

    #[test]
    fn chat_opens_markdown_in_the_viewer_and_source_at_the_requested_position() {
        for link in [
            "README.MD#L8",
            "notes.markdown:8",
            "docs/a%20guide.markdown:8:3",
            "file:///C:/work/notes.md",
        ] {
            let Some(links::Target::Path { path, line, column }) = resolve(link, "/project") else {
                panic!("file link {link}")
            };
            assert_eq!(line, if link.starts_with("file:") { 1 } else { 8 });
            assert!(
                matches!(file_action(path.clone(), line, column), FileCommand::Preview { path: opened, .. } if opened == path)
            );
        }
        assert!(matches!(
            file_action("main.rs".into(), 7, 3),
            FileCommand::Edit {
                line: 7,
                column: 3,
                ..
            }
        ));
    }

    #[test]
    fn links_use_the_originating_directory_across_platforms() {
        for (directory, file) in [("/src", "/src/audio.rs"), (r"C:\src", r"C:\src\audio.rs")] {
            assert_eq!(
                resolve("audio.rs:13:4", directory),
                Some(links::Target::Path {
                    path: file.to_owned(),
                    line: 13,
                    column: 4
                })
            );
        }
        for url in [
            "javascript:alert(1)",
            "data:text/html,bad",
            "//share/test.md",
            "file:///%5cshare/test.md",
            "%2F%2Fshare/test.md",
            "file://host/test.md",
            "custom://file.txt",
        ] {
            assert_eq!(resolve(url, "/src"), None);
        }
        assert_eq!(
            resolve("https://example.org", ""),
            Some(links::Target::Url("https://example.org".into()))
        );
        assert_eq!(resolve("src/main.rs", ""), None);
        assert_eq!(
            resolve("src/my%20module.rs#L12", "/project"),
            Some(links::Target::Path {
                path: "/project/src/my module.rs".into(),
                line: 12,
                column: 1,
            })
        );
    }
}
