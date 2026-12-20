//! Search saved source on each checkout's host. Each search owns its
//! links, so dropping the tasks also drops the remote cursors.
use super::{Field, Home, Tab, style};
use crate::workspace::Target;
use deck_protocol::{
    control::{Checkout, Command, Directory, Reply},
    files::FileCommand,
    source::{Hit, Query},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    h_flex,
    input::{InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    AppContext as _, Context, HighlightStyle, InteractiveElement as _, IntoElement as _,
    ListAlignment, ListState, ParentElement as _, StatefulInteractiveElement as _, Styled as _,
    StyledText, Subscription, Task, Window, div, prelude::FluentBuilder as _, px,
};
use std::collections::BTreeMap;

const LIMIT: usize = 500;

fn estimate(context: bool) -> gpui_kit::Pixels {
    px(if context { 54. } else { 26. })
}

fn insert_hits(scroll: &ListState, end: usize, count: usize, context: bool) {
    if count > 0 {
        // Splice preserves the visible row but gives unseen hits zero height.
        scroll.splice(end..end, count);
        scroll.clone().with_uniform_item_height(estimate(context));
    }
}

fn context_lines(hits: &[Hit], index: usize) -> (bool, bool) {
    let hit = &hits[index];
    // A line between two matches belongs to the preceding match.
    let before = !hit.before.is_empty()
        && (index == 0
            || hits[index - 1].path != hit.path
            || hit.line.saturating_sub(hits[index - 1].line) > 2);
    let after = !hit.after.is_empty()
        && hits
            .get(index + 1)
            .is_none_or(|next| next.path != hit.path || next.line.saturating_sub(hit.line) > 1);
    (before, after)
}

struct ResultGroup {
    target: Target,
    checkout: Checkout,
    hits: Vec<Hit>,
    skipped: usize,
    notice: String,
    truncated: bool,
    done: bool,
}

pub(super) struct Sources {
    fields: [Field; 3],
    query: Query,
    project: Option<String>,
    machine: Option<String>,
    results: Vec<ResultGroup>,
    tasks: Vec<Task<()>>,
    details: bool,
    context: bool,
    scroll: ListState,
    _edit: Vec<Subscription>,
}

impl Sources {
    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, Home>) -> Self {
        let fields = [
            "Search saved files",
            "Include   e.g. **/*.cpp",
            "Exclude   e.g. build/**",
        ]
        .map(|hint| cx.new(|cx| InputState::new(window, cx).placeholder(hint)));
        #[cfg(windows)]
        for (input, label) in fields
            .iter()
            .zip(["Search source", "Include files", "Exclude files"])
        {
            crate::surface_panel::sotto::field(input, label, window, cx);
        }
        let edit = fields
            .iter()
            .map(|input| {
                cx.subscribe(input, |this, _, event, cx| {
                    if this.tab == Tab::Source
                        && matches!(event, InputEvent::Change | InputEvent::PressEnter { .. })
                    {
                        this.find_source(cx);
                    }
                })
            })
            .collect();
        Self {
            fields,
            query: Query::default(),
            machine: None,
            project: None,
            results: Vec::new(),
            tasks: Vec::new(),
            details: false,
            context: false,
            scroll: ListState::new(0, ListAlignment::Top, px(100.)),
            _edit: edit,
        }
    }
}

impl Home {
    pub(super) fn start_source(
        &mut self,
        project: Option<String>,
        machine: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.tab = Tab::Source;
        self.sources.project = project;
        self.sources.machine = Some(machine);
        self.sources.fields[0].update(cx, |input, cx| input.focus(window, cx));
        self.find_source(cx);
    }

    pub(super) fn find_source(&mut self, cx: &mut Context<'_, Self>) {
        self.status.clear();
        let Some(directory) = &self.directory else {
            return;
        };
        let s = &mut self.sources;
        s.tasks.clear();
        s.results.clear();
        s.scroll.reset(0);
        cx.notify();
        let [text, include, exclude] = s
            .fields
            .each_ref()
            .map(|input| input.read(cx).value().to_string());
        if text.is_empty() {
            return;
        }
        s.query.text = text;
        s.query.include = include;
        s.query.exclude = exclude;
        let machines =
            std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine));
        // Serialize checkouts within each lane so large project lists cannot
        // exhaust the host's connection slots. Superseding a query drops the queue.
        let lanes: [_; 4] =
            std::array::from_fn(|_| std::rc::Rc::new(futures::lock::Mutex::new(())));
        for machine in machines {
            if s.machine.as_deref().is_some_and(|key| {
                key != machine.key && !(key == "local" && machine.key == directory.local.key)
            }) {
                continue;
            }
            for checkout in &machine.projects {
                if s.project
                    .as_ref()
                    .is_some_and(|id| id != &checkout.project.id)
                {
                    continue;
                }
                let Some(target) = super::participants::target(directory, machine) else {
                    use std::fmt::Write as _;
                    write!(self.status, " {} is offline.", machine.name)
                        .expect("writing to a string");
                    break;
                };
                let index = s.results.len();
                s.results.push(ResultGroup {
                    target: target.clone(),
                    checkout: checkout.clone(),
                    hits: Vec::new(),
                    skipped: 0,
                    notice: String::new(),
                    truncated: false,
                    done: false,
                });
                let mut query = Some(Query {
                    project: checkout.project.id.clone(),
                    ..s.query.clone()
                });
                let lane = lanes[index % lanes.len()].clone();
                s.tasks.push(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _active = lane.lock().await;
                    let mut connection = None;
                    loop {
                        let start = query.take();
                        let host = target.clone();
                        let result = cx
                            .background_executor()
                            .spawn(async move {
                                let mut link = match connection {
                                    Some(link) => link,
                                    None => host.connect()?,
                                };
                                let Reply::Matches(page) =
                                    link.call(Command::File(FileCommand::Search(start)))?
                                else {
                                    anyhow::bail!("missing results")
                                };
                                Ok::<_, anyhow::Error>((link, page))
                            })
                            .await;
                        let Ok(next) = this.update(cx, |this, cx| {
                            let sources = &mut this.sources;
                            let header = sources
                                .results
                                .get(..index)?
                                .iter()
                                .map(|group| group.hits.len() + 1)
                                .sum::<usize>();
                            let group = sources.results.get_mut(index)?;
                            cx.notify();
                            group.done = true;
                            sources.scroll.remeasure_items(header..header + 1);
                            match result {
                                Err(error) => group.notice = format!("{error:#}"),
                                Ok((link, page)) => {
                                    group.skipped += page.skipped;
                                    let old = group.hits.len();
                                    let left = LIMIT - old;
                                    let truncated = page.hits.len() > left;
                                    group.hits.extend(page.hits.into_iter().take(left));
                                    let end = header + 1 + old;
                                    insert_hits(
                                        &sources.scroll,
                                        end,
                                        group.hits.len() - old,
                                        sources.context,
                                    );
                                    if page.more && group.hits.len() < LIMIT {
                                        group.done = false;
                                        return Some(link);
                                    }
                                    group.truncated = truncated || page.more;
                                }
                            }
                            None
                        }) else {
                            return;
                        };
                        connection = next;
                        if connection.is_none() {
                            return;
                        }
                    }
                }));
            }
        }
        // Each checkout has a header followed by the hits received so far.
        s.scroll
            .reset_with_uniform_height(s.results.len(), estimate(s.context));
    }

    fn source_filter(
        &self,
        project: bool,
        choices: BTreeMap<String, String>,
        cx: &Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        let (id, selected, all) = if project {
            ("scope-project", &self.sources.project, "All projects")
        } else {
            ("scope-machine", &self.sources.machine, "All machines")
        };
        let label = selected.as_ref().map_or_else(
            || all.to_owned(),
            |key| choices.get(key).cloned().unwrap_or_else(|| key.clone()),
        );
        let weak = cx.entity().downgrade();
        style::selector(cx, id)
            .label(label)
            .dropdown_menu(move |mut menu, _, _| {
                for (key, name) in std::iter::once((None, all.to_owned())).chain(
                    choices
                        .iter()
                        .map(|(key, name)| (Some(key.clone()), name.clone())),
                ) {
                    let weak = weak.clone();
                    menu = menu.item(PopupMenuItem::new(name).on_click(move |_, _, cx| {
                        let _closed = weak.update(cx, |this, cx| {
                            if project {
                                this.sources.project.clone_from(&key);
                            } else {
                                this.sources.machine.clone_from(&key);
                            }
                            this.find_source(cx);
                        });
                    }));
                }
                menu
            })
    }

    fn source_row(&self, mut position: usize, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let s = &self.sources;
        let mut row = v_flex().w_full().pl_3().pr(style::SCROLL_GUTTER).pb_1();
        for (index, group) in s.results.iter().enumerate() {
            if position == 0 {
                if s.results.len() > 1 {
                    let label = format!(
                        "{}    {}{}",
                        deck_protocol::paths::location(
                            Some(&group.checkout.project.name),
                            &group.target.name()
                        ),
                        group.hits.len(),
                        if group.truncated { "+" } else { "" },
                    );
                    row = row.child(div().mt_2().text_color(style::accent()).child(label));
                }
                if group.skipped > 0 {
                    row = row.child(format!(
                        "Skipped {} large or unreadable files",
                        group.skipped
                    ));
                }
                if !group.notice.is_empty() {
                    row = row.child(group.notice.clone());
                }
                return row;
            }
            let i = position - 1;
            let Some(hit) = group.hits.get(i) else {
                position = i - group.hits.len();
                continue;
            };
            if i == 0 || group.hits[i - 1].path != hit.path {
                row = row.child(
                    div()
                        .mt_2()
                        .truncate()
                        .text_color(style::accent())
                        .child(hit.path.clone()),
                );
            }
            let target = group.target.clone();
            let file = crate::file_ops::join(&group.checkout.path, &hit.path);
            let (line, column) = (hit.line, hit.column);
            let range = hit.start..hit.end;
            let highlight = HighlightStyle {
                background_color: Some(style::accent().opacity(0.35)),
                ..HighlightStyle::default()
            };
            let text = StyledText::new(hit.text.clone()).with_highlights([(range, highlight)]);
            let number = line.to_string();
            let (before, after) = context_lines(&group.hits, i);
            return row.child(
                v_flex()
                    .id(("source-hit", index * LIMIT + i))
                    .flex_none()
                    .ml_3()
                    .map(|row| style::row(row, false))
                    .font_family(crate::grid_view::font_family())
                    .text_size(crate::grid_view::font_size(cx))
                    .when(s.context && before, |r| {
                        r.child(
                            div()
                                .ml(px(58.))
                                .truncate()
                                .text_color(style::muted())
                                .child(hit.before.clone()),
                        )
                    })
                    .child(
                        h_flex()
                            .child(
                                div()
                                    .w(px(58.))
                                    .pr_3()
                                    .text_right()
                                    .flex_none()
                                    .text_color(style::muted())
                                    .child(number),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(text)),
                    )
                    .when(s.context && after, |r| {
                        r.child(
                            div()
                                .ml(px(58.))
                                .truncate()
                                .text_color(style::muted())
                                .child(hit.after.clone()),
                        )
                    })
                    .on_click(move |_, _, cx| {
                        crate::edit_at(target.clone(), file.clone(), line, column, cx);
                    }),
            );
        }
        row
    }

    pub(super) fn source_panel(
        &self,
        directory: &Directory,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        let s = &self.sources;
        let projects = super::search::projects(directory);
        let mut machines = BTreeMap::new();
        for machine in
            std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine))
        {
            machines.insert(
                if machine.key == directory.local.key {
                    "local".to_owned()
                } else {
                    machine.key.clone()
                },
                machine.name.clone(),
            );
        }
        let mut row = h_flex().gap_1().child(super::search_box(&s.fields[0], cx));
        for (label, tip, on, icon) in [
            ("Aa", "Match case", s.query.case, IconName::CaseSensitive),
            ("Word", "Whole words", s.query.word, IconName::WholeWord),
            (".*", "Regular expression", s.query.regex, IconName::Regex),
            ("Filters", "File filters", s.details, IconName::ListFilter),
        ] {
            row = row.child(
                style::toggle(label, on, cx)
                    .icon(icon)
                    .accessibility_label(tip)
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let s = &mut this.sources;
                        match label {
                            "Aa" => s.query.case = !on,
                            "Word" => s.query.word = !on,
                            ".*" => s.query.regex = !on,
                            _ => {
                                s.details = !on;
                                cx.notify();
                                return;
                            }
                        }
                        this.find_source(cx);
                    })),
            );
        }
        let count: usize = s.results.iter().map(|g| g.hits.len()).sum();
        let busy = s.results.iter().any(|g| !g.done);
        let filters = h_flex()
            .gap_2()
            .child(self.source_filter(false, machines, cx))
            .child(self.source_filter(true, projects, cx))
            .child(
                style::toggle("context", s.context, cx)
                    .label("Context")
                    .tooltip("Show the preceding and following lines")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sources.context = !this.sources.context;
                        let scroll = &this.sources.scroll;
                        let top = scroll.logical_scroll_top();
                        scroll.reset_with_uniform_height(
                            scroll.item_count(),
                            estimate(this.sources.context),
                        );
                        scroll.scroll_to(top);
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(div().text_color(style::muted()).child(if busy {
                format!("Searching   {count}")
            } else if s.results.is_empty() {
                String::new()
            } else if s.results.len() == 1 && s.results[0].truncated {
                format!("First {LIMIT} matches")
            } else if s.results.iter().any(|group| group.truncated) {
                format!("{count}+ matching lines")
            } else if count == 1 {
                "1 matching line".to_owned()
            } else {
                format!("{count} matching lines")
            }));
        let list = gpui_kit::list(
            s.scroll.clone(),
            cx.processor(|this, position, _, cx| this.source_row(position, cx).into_any_element()),
        )
        .size_full();
        let form = v_flex().gap_2().p_3();
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.navigation(cx))
            .child(form.child(row).child(filters).when(s.details, |panel| {
                panel.child(
                    h_flex()
                        .gap_2()
                        .child(super::search_box(&s.fields[1], cx))
                        .child(super::search_box(&s.fields[2], cx))
                        .child(
                            style::quiet("ignored")
                                .label("Respect .gitignore")
                                .icon(if s.query.ignored {
                                    IconName::Square
                                } else {
                                    IconName::SquareCheck
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sources.query.ignored = !this.sources.query.ignored;
                                    this.find_source(cx);
                                })),
                        ),
                )
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(style::scrollbar("sources", &s.scroll)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unseen_source_pages_count_toward_scroll_range_without_moving_the_reader() {
        let scroll = ListState::new(2, ListAlignment::Top, px(100.))
            .with_uniform_item_height(estimate(false));
        let mut top = scroll.logical_scroll_top();
        top.item_ix = 1;
        scroll.scroll_to(top);
        insert_hits(&scroll, 1, 500, false);
        assert_eq!(scroll.logical_scroll_top().item_ix, 501);
        assert!(scroll.max_offset_for_scrollbar().y >= px(13_000.));
    }

    #[test]
    fn source_context_shows_each_line_once_per_file() {
        let hit = |path: &str, line| Hit {
            path: path.into(),
            line,
            column: 1,
            start: 0,
            end: 1,
            text: "a".into(),
            before: "b".into(),
            after: "c".into(),
        };
        let hits = [hit("a", 5), hit("a", 6), hit("a", 8), hit("b", 9)];
        assert_eq!(context_lines(&hits, 0), (true, false));
        assert_eq!(context_lines(&hits, 1), (false, true));
        assert_eq!(context_lines(&hits, 2), (false, true));
        assert_eq!(context_lines(&hits, 3), (true, true));
    }
}
