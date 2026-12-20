//! The project picker lives only while its title-bar popover is open.
use super::{
    Columns, IconName, ListKind, ROW_HEIGHT, ResultRow, Scope, confirm_import, fetch, merge,
    offsets, open, participants, resume, style,
};
use deck_protocol::{
    archive::Query,
    control::{Directory, Link},
};
use gpui_kit::component::{
    Disableable as _, h_flex,
    input::{Input, InputEvent, InputState},
    popover::{Popover, PopoverState},
    v_flex,
};
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};

pub(crate) fn recent(project: String, cx: &App) -> Popover {
    Popover::new("recent-sessions")
        .anchor(Anchor::TopCenter)
        .trigger(style::icon_button(
            cx,
            "search-project",
            IconName::Search,
            "Recent project sessions",
        ))
        .content(move |_, window, cx| {
            let popup = cx.weak_entity();
            window.use_keyed_state("recent-list", cx, |window, cx: &mut Context<'_, Recent>| {
                let input =
                    cx.new(|cx| InputState::new(window, cx).placeholder("Filter by session name"));
                #[cfg(windows)]
                crate::surface_panel::sotto::field(&input, "Filter by session name", window, cx);
                let change =
                    cx.subscribe_in(
                        &input,
                        window,
                        |this, input, event, window, cx| match event {
                            InputEvent::Change => {
                                this.filter = super::value(input, cx);
                                this.scroll = UniformListScrollHandle::new();
                                this.filter_rows();
                                cx.notify();
                            }
                            InputEvent::PressEnter { .. } => {
                                if let Some(&index) = this.matches.first() {
                                    this.choose(index, window, cx);
                                }
                            }
                            _ => {}
                        },
                    );
                input.update(cx, |input, cx| input.focus(window, cx));
                let mut recent = Recent {
                    project: project.clone(),
                    popup,
                    input,
                    filter: String::new(),
                    matches: Vec::new(),
                    _change: change,
                    directory: None,
                    rows: vec![],
                    scroll: UniformListScrollHandle::new(),
                    loading: false,
                    more: true,
                    notice: String::new(),
                };
                recent.load(cx);
                recent
            })
        })
}

struct Recent {
    project: String,
    popup: WeakEntity<PopoverState>,
    input: Entity<InputState>,
    filter: String,
    matches: Vec<usize>,
    _change: Subscription,
    directory: Option<Directory>,
    rows: Vec<ResultRow>,
    scroll: UniformListScrollHandle,
    loading: bool,
    more: bool,
    notice: String,
}

fn matching_names<'a>(titles: impl Iterator<Item = &'a str>, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    titles
        .enumerate()
        .filter_map(|(index, title)| {
            (needle.is_empty() || title.to_lowercase().contains(&needle)).then_some(index)
        })
        .collect()
}

impl Recent {
    fn filter_rows(&mut self) {
        let start = std::time::Instant::now();
        self.matches = matching_names(
            self.rows.iter().map(|row| row.item.title.as_str()),
            &self.filter,
        );
        if deck_protocol::profiling() {
            tracing::info!(
                elapsed_us = start.elapsed().as_micros(),
                rows = self.rows.len(),
                "filtered recent sessions"
            );
        }
    }

    fn load(&mut self, cx: &mut Context<'_, Self>) {
        if self.loading || !self.more {
            return;
        }
        self.loading = true;
        let start = std::time::Instant::now();
        let query = Query {
            project: Some(self.project.clone()),
            ..Query::default()
        };
        let offsets = offsets(&self.rows);
        let existing = self.directory.clone();
        cx.spawn(async move |this, cx| {
            let directory = match existing {
                Some(directory) => Ok(directory),
                None => {
                    cx.background_executor()
                        .spawn(async { Link::local()?.directory() })
                        .await
                }
            };
            let result = match directory {
                Ok(directory) => {
                    let (rows, more, notice, _) = fetch(
                        &directory,
                        query,
                        None,
                        offsets,
                        cx.background_executor().clone(),
                    )
                    .await;
                    Ok((directory, rows, more, notice))
                }
                Err(error) => Err(error),
            };
            let _closed = this.update(cx, |this, cx| {
                this.loading = false;
                if deck_protocol::profiling() {
                    tracing::info!(
                        elapsed_us = start.elapsed().as_micros(),
                        offset = this.rows.len(),
                        "recent sessions ready"
                    );
                }
                match result {
                    Ok((directory, rows, more, notice)) => {
                        this.directory = Some(directory);
                        this.notice = notice;
                        this.more = merge(&mut this.rows, rows) && more;
                        this.filter_rows();
                    }
                    Err(error) => {
                        this.notice = format!("{error:#}");
                        this.more = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn dismiss(&self, window: &mut Window, cx: &mut App) {
        let _closed = self.popup.update(cx, |popup, cx| popup.dismiss(window, cx));
    }

    fn choose(&self, index: usize, window: &mut Window, cx: &mut App) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let Some(directory) = &self.directory else {
            return;
        };
        let Some(target) = directory
            .machine(&row.host)
            .ok()
            .and_then(|machine| participants::target(directory, machine))
        else {
            return;
        };
        self.dismiss(window, cx);
        if let Some(id) = row.item.open {
            crate::open_at(target, Some(id), cx);
        } else if row.item.available {
            let key = row.item.key.clone();
            let launch = move |cx: &mut App| {
                cx.spawn(async move |cx| {
                    let owner = target.clone();
                    let result = cx
                        .background_executor()
                        .spawn(async move { resume(&owner, key, false, None) })
                        .await;
                    cx.update(|cx| match result {
                        Ok(id) => crate::open_at(target, Some(id), cx),
                        Err(error) => crate::show_error("Cannot resume session", &error, cx),
                    });
                })
                .detach();
            };
            if row.item.imported {
                confirm_import(window, cx, launch);
            } else {
                launch(cx);
            }
        } else {
            open(
                Scope::Conversation {
                    project: self.project.clone(),
                    host: row.host.clone(),
                    key: row.item.key.clone(),
                },
                cx,
            );
        }
    }
}

impl Render for Recent {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let size = window.viewport_size();
        let width = (f32::from(size.width) - 60.).clamp(220., 620.);
        let count = self.matches.len();
        let filtering = !self.filter.is_empty();
        let visible = u16::try_from(count.clamp(1, 15)).unwrap_or(15);
        let height =
            (f32::from(size.height) - 210.).clamp(ROW_HEIGHT, ROW_HEIGHT * f32::from(visible));
        let panel = v_flex()
            .w(px(width))
            .text_sm()
            .text_color(style::foreground());
        #[cfg(windows)]
        let panel = panel.children(crate::surface_panel::sotto::inline(self.input.read(cx), cx));
        let mut panel = panel.child(div().mb_1().child(Input::new(&self.input).cleanable(true)));
        if count == 0 {
            panel = panel.child(
                div()
                    .p_2()
                    .text_color(style::muted())
                    .child(if self.loading {
                        "Loading sessions…"
                    } else if filtering {
                        "No matching recent sessions"
                    } else if self.notice.is_empty() {
                        "No project sessions"
                    } else {
                        "No sessions available"
                    }),
            );
        } else {
            let columns = Columns {
                location: if width >= 360. { 76. } else { 0. },
                date: width >= 480.,
            };
            let list = uniform_list(
                "recent-results",
                count,
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    // Filtering is local. A short result list must not drain the entire archive.
                    if !filtering && style::near_list_end(range.end, this.rows.len()) {
                        this.load(cx);
                    }
                    range
                        .filter_map(|index| {
                            let index = *this.matches.get(index)?;
                            let row = this.rows.get(index)?;
                            Some(
                                div().pr(style::SCROLL_GUTTER).child(
                                    row.line(
                                        this.directory.as_ref()?,
                                        index,
                                        columns,
                                        false,
                                        ListKind::Recent,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| this.choose(index, window, cx),
                                    )),
                                ),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll)
            .size_full();
            panel = panel.child(
                div()
                    .relative()
                    .h(px(height))
                    .child(list)
                    .child(style::scrollbar("recent-bar", &self.scroll)),
            );
        }
        panel
            .when(
                filtering && self.more && self.directory.is_some(),
                |panel| {
                    panel.child(
                        style::quiet("more-sessions")
                            .label("Load older sessions")
                            .disabled(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load(cx);
                                cx.notify();
                            })),
                    )
                },
            )
            .when(!self.notice.is_empty(), |panel| {
                panel.child(
                    div()
                        .truncate()
                        .text_color(style::muted())
                        .child(self.notice.clone()),
                )
            })
            .child(
                h_flex()
                    .mt_1()
                    .pt_1()
                    .border_t_1()
                    .border_color(style::border())
                    .child(
                        style::quiet("full-history")
                            .w_full()
                            .icon(IconName::Search)
                            .label("Search project history")
                            .tooltip("Open History in home (Ctrl+Shift+H)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss(window, cx);
                                open(Scope::Project(this.project.clone()), cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::matching_names;

    #[test]
    fn filtering_keeps_original_row_indices_in_recency_order() {
        let titles = ["Build", "Review Git status", "Review", "Git history"];
        assert_eq!(matching_names(titles.into_iter(), " gIt "), [1, 3]);
        assert_eq!(matching_names(titles.into_iter(), ""), [0, 1, 2, 3]);
        assert_eq!(
            matching_names(titles.into_iter(), "missing"),
            Vec::<usize>::new()
        );
    }
}
