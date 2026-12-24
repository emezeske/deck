//! Where the plan limits went: a line for each limit, and below it who used
//! the most in the stretch of time dragged over the graph.
use super::overview::{problem, title};
use super::{Home, Tab, header, muted, scrollable};
use crate::fleet::{self, Answer};
use crate::{assets, style};
use anyhow::bail;
use deck_protocol::{
    SurfaceIcon,
    control::{Command, Reply},
    live::Provider,
    quota::{DAY, Group, HOUR, History, Limit, Reading, Share, merge, same_window, shares},
};
use gpui_kit::{
    AnyElement, Bounds, Context, Div, Hsla, InteractiveElement as _, IntoElement as _, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Task, canvas,
    component::{h_flex, tooltip::Tooltip, v_flex},
    div, point,
    prelude::FluentBuilder as _,
    px, relative,
};
use jiff::{Timestamp, ToSpan as _, tz::TimeZone};
use std::{cell::Cell, rc::Rc, time::Duration};

const REFRESH: Duration = Duration::from_mins(1);
const HEIGHT: Pixels = px(170.);
/// The percentages beside the graph.
const SCALE: Pixels = px(36.);
/// A press that moves less than this is a click, which clears the range.
const SLACK: Pixels = px(4.);
const ROWS: usize = 100;
/// A row with a smaller share than one in this many would read 0.0%.
const LEAST: u64 = 2000;

/// The answers of every machine, for the days asked for.
struct Loaded {
    days: u8,
    /// When the graph starts and ends, in Unix seconds.
    span: (i64, i64),
    machines: Vec<Answer<History>>,
    limits: Vec<Limit>,
}

pub(super) struct Quota {
    provider: Provider,
    group: Group,
    days: u8,
    loaded: Option<Loaded>,
    /// Whole hours, in Unix seconds.
    range: Option<(i64, i64)>,
    /// Where the button went down on the graph.
    anchor: Option<Pixels>,
    hover: Option<i64>,
    /// Where the graph was last drawn.
    plot: Rc<Cell<Bounds<Pixels>>>,
    scroll: ScrollHandle,
    /// Asks again each minute while the tab is shown.
    task: Option<Task<()>>,
}

impl Quota {
    pub(super) fn new() -> Self {
        Self {
            provider: Provider::Claude,
            group: Group::Session,
            days: 7,
            loaded: None,
            range: None,
            anchor: None,
            hover: None,
            plot: Rc::default(),
            scroll: ScrollHandle::new(),
            task: None,
        }
    }

    /// The time under a position, held within the graph.
    fn time(&self, x: Pixels) -> Option<i64> {
        let (from, to) = self.loaded.as_ref()?.span;
        let plot = self.plot.get();
        if plot.size.width <= px(0.) {
            return None;
        }
        let part = f64::from((x - plot.left()) / plot.size.width).clamp(0., 1.);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "a few weeks of seconds"
        )]
        let offset = ((to - from) as f64 * part) as i64;
        Some(from + offset)
    }
}

/// The whole hours that two times on the graph cover.
fn hours(a: i64, b: i64) -> (i64, i64) {
    let (from, to) = (a.min(b), a.max(b));
    (
        from.div_euclid(HOUR) * HOUR,
        (to.div_euclid(HOUR) + 1) * HOUR,
    )
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "only a position on the graph"
)]
fn fraction(time: i64, (from, to): (i64, i64)) -> f32 {
    // Hosts answer in whole hours, so readings can start before the graph,
    // and one with a fast clock can end after it.
    ((time - from) as f64 / (to - from).max(1) as f64).clamp(0., 1.) as f32
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "shown with one decimal"
)]
fn portion(weight: u64, total: u64) -> f32 {
    (weight as f64 / total.max(1) as f64) as f32
}

/// How many points a limit rose, whatever its resets took away.
fn risen(readings: &[Reading], (from, to): (i64, i64)) -> u32 {
    readings
        .windows(2)
        .filter(|pair| pair[1].time > from && pair[1].time <= to)
        .map(|pair| {
            let start = if same_window(&pair[0], &pair[1]) && pair[0].percent <= pair[1].percent {
                pair[0].percent
            } else {
                0
            };
            u32::from(pair[1].percent - start)
        })
        .sum()
}

/// The reading that held at a time.
fn at(limit: &Limit, time: i64) -> Option<&Reading> {
    let after = limit
        .readings
        .partition_point(|reading| reading.time <= time);
    limit.readings.get(after.checked_sub(1)?)
}

fn local(time: i64, zone: &TimeZone, format: &str) -> String {
    Timestamp::from_second(time).map_or_else(
        |_| String::new(),
        |time| zone.to_datetime(time).strftime(format).to_string(),
    )
}

/// Midnights within the graph, `step` days apart.
fn midnights((from, to): (i64, i64), step: i64, zone: &TimeZone) -> Vec<i64> {
    let Ok(start) = Timestamp::from_second(from) else {
        return Vec::new();
    };
    let mut date = zone.to_datetime(start).date();
    let mut found = Vec::new();
    loop {
        let Ok(next) = date.checked_add(step.days()) else {
            return found;
        };
        date = next;
        let Ok(midnight) = zone.to_timestamp(date.at(0, 0, 0, 0)) else {
            return found;
        };
        let time = midnight.as_second();
        if time >= to {
            return found;
        }
        found.push(time);
    }
}

/// `claude-opus-5-6` as people write it.
fn model_name(model: Option<&str>) -> String {
    let Some(model) = model else {
        return "Unknown model".into();
    };
    let Some(rest) = model.strip_prefix("claude-") else {
        return model.to_owned();
    };
    let rest = rest.split('[').next().unwrap_or(rest);
    let mut words = rest.split('-');
    let family = words.next().unwrap_or_default();
    // A release date can follow the version.
    let version: Vec<_> = words.filter(|word| word.len() < 8).collect();
    let mut letters = family.chars();
    let family: String = letters
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(letters)
        .collect();
    format!("{family} {}", version.join("."))
        .trim_end()
        .to_owned()
}

fn color(index: usize) -> Hsla {
    match index {
        0 => style::accent(),
        1 => style::tone(214),
        2 => style::tone(242),
        _ => style::tone(176),
    }
}

fn draw(
    limits: &[&Limit],
    span: (i64, i64),
    bounds: Bounds<Pixels>,
    window: &mut gpui_kit::Window,
) {
    let place = |reading: &Reading| {
        bounds.origin
            + point(
                bounds.size.width * fraction(reading.time, span),
                bounds.size.height * (1. - f32::from(reading.percent) / 100.),
            )
    };
    // The first limit is the one that matters most, so it goes on top.
    for (index, limit) in limits.iter().enumerate().rev() {
        let mut path = gpui_kit::PathBuilder::stroke(px(if index == 0 { 2. } else { 1.5 }));
        let mut last: Option<&Reading> = None;
        for reading in &limit.readings {
            // A reset starts a new line rather than drawing a fall.
            if last.is_some_and(|last| same_window(last, reading)) {
                path.line_to(place(reading));
            } else {
                path.move_to(place(reading));
            }
            last = Some(reading);
        }
        match path.build() {
            Ok(shape) => window.paint_path(shape, color(index)),
            Err(error) => tracing::warn!(?error, "drawing the quota graph"),
        }
    }
}

impl Home {
    pub(super) fn start_quota(&mut self, cx: &mut Context<'_, Self>) {
        self.tab = Tab::Quota;
        self.status.clear();
        self.load_quota(cx);
    }

    fn load_quota(&mut self, cx: &mut Context<'_, Self>) {
        let days = self.quota.days;
        // Replacing the task drops an answer for other days.
        self.quota.task = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(Some(directory)) = this.read_with(cx, |this, _| {
                    (this.tab == Tab::Quota)
                        .then(|| this.directory.clone())
                        .flatten()
                }) else {
                    return;
                };
                let machines = cx
                    .background_executor()
                    .spawn(async move {
                        fleet::ask(&directory, "quota-history", |mut link| {
                            match link.call(Command::QuotaHistory(days))? {
                                Reply::QuotaHistory(history) => Ok(*history),
                                _ => bail!("unexpected reply about quota history"),
                            }
                        })
                    })
                    .await;
                let applied = this.update(cx, |this, cx| {
                    let to = Timestamp::now().as_second();
                    let limits = merge(
                        machines
                            .iter()
                            .filter_map(|answer| answer.reply.as_ref().ok()),
                    );
                    this.quota.loaded = Some(Loaded {
                        days,
                        span: (to - i64::from(days) * DAY, to),
                        machines,
                        limits,
                    });
                    cx.notify();
                });
                if applied.is_err() {
                    return;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        }));
        cx.notify();
    }

    fn quota_moved(&mut self, event: &MouseMoveEvent, cx: &mut Context<'_, Self>) {
        let quota = &mut self.quota;
        // The button can come up outside the window.
        if event.pressed_button != Some(MouseButton::Left) {
            quota.anchor = None;
        }
        let x = event.position.x;
        let inside = quota.plot.get().contains(&event.position);
        let hover = (inside || quota.anchor.is_some())
            .then(|| quota.time(x))
            .flatten();
        let range = match quota.anchor {
            Some(anchor) if (x - anchor).abs() >= SLACK => {
                quota.time(anchor).zip(hover).map(|(a, b)| hours(a, b))
            }
            _ => quota.range,
        };
        if (hover, range) != (quota.hover, quota.range) {
            quota.hover = hover;
            quota.range = range;
            cx.notify();
        }
    }

    fn quota_choices(&self, cx: &Context<'_, Self>) -> Div {
        let quota = &self.quota;
        let providers = [
            (SurfaceIcon::ClaudeCode, Provider::Claude),
            (SurfaceIcon::Codex, Provider::Codex),
        ]
        .map(|(icon, provider)| {
            style::tab(assets::application(icon), quota.provider == provider).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.quota.provider = provider;
                    cx.notify();
                },
            ))
        });
        let spans = [("7 days", 7), ("28 days", 28)].map(|(label, days)| {
            style::tab(label, quota.days == days).on_click(cx.listener(move |this, _, _, cx| {
                this.quota.days = days;
                this.quota.range = None;
                this.load_quota(cx);
            }))
        });
        header()
            .gap_3()
            .children(providers)
            .child(div().flex_1())
            .children(spans)
    }

    /// Names the lines, with their values now or under the pointer.
    fn quota_legend(&self, limits: &[&Limit], zone: &TimeZone) -> Div {
        let hover = self.quota.hover;
        h_flex()
            .h(px(24.))
            .px_1()
            .gap_4()
            .children(limits.iter().enumerate().map(|(index, limit)| {
                let reading = match hover {
                    Some(time) => at(limit, time),
                    None => limit.readings.last(),
                };
                h_flex()
                    .gap_2()
                    .flex_none()
                    .child(div().w(px(12.)).h(px(3.)).rounded_full().bg(color(index)))
                    .child(limit.label.clone())
                    .child(
                        div().w(px(40.)).text_color(muted()).child(
                            reading.map_or_else(
                                || "-".into(),
                                |reading| format!("{}%", reading.percent),
                            ),
                        ),
                    )
            }))
            .children(hover.map(|time| {
                div().min_w_0().truncate().text_color(muted()).child(local(
                    time,
                    zone,
                    "%a %b %-d %H:%M",
                ))
            }))
    }

    fn quota_graph(
        &self,
        loaded: &Loaded,
        limits: &[&Limit],
        width: Pixels,
        zone: &TimeZone,
        cx: &Context<'_, Self>,
    ) -> Div {
        let span = loaded.span;
        let owned: Vec<Limit> = limits.iter().map(|limit| (*limit).clone()).collect();
        let plot = self.quota.plot.clone();
        let stripe = |time: i64| {
            div()
                .absolute()
                .top_0()
                .h_full()
                .w(px(1.))
                .left(relative(fraction(time, span)))
        };
        // Leave each date about 70 pixels.
        let step = [1_u8, 2, 4]
            .into_iter()
            .find(|step| width >= px(70.) * (f32::from(loaded.days) / f32::from(*step)))
            .unwrap_or(7);
        let days = midnights(span, step.into(), zone);
        let level = |percent: f32| {
            div()
                .absolute()
                .left_0()
                .w_full()
                .h(px(1.))
                .top(relative(1. - percent))
                .bg(style::border())
        };
        let area = div()
            .id("quota-graph")
            .relative()
            .flex_1()
            .min_w_0()
            .h(HEIGHT)
            .cursor_crosshair()
            .children([0., 0.5, 1.].map(level))
            .children(
                days.iter()
                    .map(|time| stripe(*time).bg(style::border().opacity(0.6))),
            )
            .children(self.quota.range.map(|(from, to)| {
                let start = fraction(from, span);
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .left(relative(start))
                    .w(relative(fraction(to, span) - start))
                    .bg(style::accent().opacity(0.18))
            }))
            .child(
                canvas(
                    move |bounds, _, _| plot.set(bounds),
                    move |bounds, (), window, _| {
                        let limits: Vec<_> = owned.iter().collect();
                        draw(&limits, span, bounds, window);
                    },
                )
                .absolute()
                .size_full(),
            )
            // Also shows a limit that has a single reading so far.
            .children(limits.iter().enumerate().filter_map(|(index, limit)| {
                let last = limit.readings.last()?;
                Some(
                    div()
                        .absolute()
                        .size(px(6.))
                        .rounded_full()
                        .bg(color(index))
                        .left(relative(fraction(last.time, span)))
                        .top(relative(1. - f32::from(last.percent) / 100.))
                        .ml(px(-3.))
                        .mt(px(-3.)),
                )
            }))
            .children(self.quota.hover.map(|time| stripe(time).bg(muted())))
            // A pointer that leaves the window sends no move outside the graph.
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                if !over && this.quota.anchor.is_none() {
                    this.quota.hover = None;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.quota.anchor = Some(event.position.x);
                    this.quota.range = None;
                    cx.notify();
                }),
            );
        let scale = |text: &'static str, top: f32| {
            div()
                .absolute()
                .right(px(6.))
                .top(relative(top))
                .mt(px(-8.))
                .child(text)
        };
        v_flex()
            .child(
                h_flex()
                    .child(
                        div()
                            .relative()
                            .w(SCALE)
                            .h(HEIGHT)
                            .flex_none()
                            .text_xs()
                            .text_color(muted())
                            .child(scale("100%", 0.))
                            .child(scale("50%", 0.5))
                            .child(scale("0%", 1.)),
                    )
                    .child(area),
            )
            .child(
                div()
                    .relative()
                    .ml(SCALE)
                    .h(px(20.))
                    .text_xs()
                    .text_color(muted())
                    .children(days.iter().filter_map(|time| {
                        let left = fraction(*time, span);
                        // The last one has no room before the edge.
                        (left < 0.94).then(|| {
                            div()
                                .absolute()
                                .top(px(4.))
                                .left(relative(left))
                                .child(local(*time, zone, "%a %-d"))
                        })
                    })),
            )
    }

    /// What the table below covers, and how far the limits rose in it.
    fn quota_range(
        &self,
        loaded: &Loaded,
        limits: &[&Limit],
        zone: &TimeZone,
        cx: &Context<'_, Self>,
    ) -> Div {
        let range = self.quota.range;
        let covered = range.unwrap_or(loaded.span);
        let label = range.map_or_else(
            || format!("Last {} days", loaded.days),
            |(from, to)| {
                format!(
                    "{} to {}",
                    local(from, zone, "%a %b %-d %H:%M"),
                    local(to, zone, "%a %b %-d %H:%M")
                )
            },
        );
        // The short window refills many times a day, so its rise says little.
        let rises: Vec<_> = limits
            .iter()
            .filter(|limit| limit.label != "5 hours")
            .map(|limit| {
                format!(
                    "{} rose {} points",
                    limit.label,
                    risen(&limit.readings, covered)
                )
            })
            .collect();
        h_flex()
            .min_h(px(28.))
            .px_1()
            .gap_3()
            .child(title(label).flex_none())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(muted())
                    .child(rises.join(", ")),
            )
            .child(div().flex_1())
            .when(range.is_some(), |row| {
                row.child(
                    style::button("Show all").on_click(cx.listener(|this, _, _, cx| {
                        this.quota.range = None;
                        cx.notify();
                    })),
                )
            })
    }

    fn quota_row(
        &self,
        loaded: &Loaded,
        index: usize,
        row: &Share<'_>,
        total: u64,
        width: Pixels,
    ) -> Option<AnyElement> {
        let part = row.parts.first()?;
        let spending = part.spending;
        let machine = loaded.machines.get(part.machine)?;
        let project = spending.project.as_deref().unwrap_or("general");
        let name = match self.quota.group {
            Group::Session => spending
                .title
                .as_deref()
                .and_then(|title| title.lines().find(|line| !line.trim().is_empty()))
                .unwrap_or("Untitled session")
                .to_owned(),
            Group::Project => project.to_owned(),
            Group::Model => model_name(spending.model.as_deref()),
            Group::Machine => machine.name.clone(),
        };
        let session = self.quota.group == Group::Session;
        let share = portion(row.weight, total);
        let target = (session).then_some(spending.open).flatten().and_then(|id| {
            self.people
                .destination(&format!("{}/{}", machine.key, id.0))
        });
        let models: Vec<_> = row
            .parts
            .iter()
            .map(|part| {
                format!(
                    "{} {:.0}%",
                    model_name(part.spending.model.as_deref()),
                    portion(part.weight, row.weight) * 100.
                )
            })
            .collect();
        let hint = format!("{name}\n{project}/{}\n{}", machine.name, models.join(", "));
        let line = h_flex()
            .id(("quota-row", index))
            .h(px(28.))
            .px_1()
            .gap_3()
            .child(
                div()
                    .w(px(46.))
                    .flex_none()
                    .text_right()
                    .child(format!("{:.1}%", share * 100.)),
            )
            .child(
                div()
                    .w(px(90.))
                    .h(px(8.))
                    .flex_none()
                    .rounded_xs()
                    .bg(style::border())
                    .child(
                        div()
                            .h_full()
                            .rounded_xs()
                            .w(relative(share))
                            .bg(style::accent().opacity(0.7)),
                    ),
            )
            .child(div().flex_1().min_w_0().truncate().child(name))
            .when(session && width >= px(520.), |line| {
                line.child(
                    div()
                        .w(px(170.))
                        .flex_none()
                        .truncate()
                        .text_color(muted())
                        .child(format!("{project}/{}", machine.name)),
                )
            })
            .when(session && width >= px(720.), |line| {
                line.child(
                    div()
                        .w(px(110.))
                        .flex_none()
                        .truncate()
                        .text_color(muted())
                        .child(model_name(spending.model.as_deref())),
                )
            })
            .when(session, |line| {
                line.tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            });
        Some(match target {
            Some(target) => style::row(line, false)
                .on_click(move |_, _, cx| target.open(cx))
                .into_any_element(),
            None => line.into_any_element(),
        })
    }

    fn quota_table(&self, loaded: &Loaded, width: Pixels, cx: &Context<'_, Self>) -> Div {
        let quota = &self.quota;
        let rows = shares(
            loaded.machines.iter().map(|answer| {
                answer
                    .reply
                    .as_ref()
                    .map_or(&[][..], |history| &history.spending)
            }),
            quota.provider,
            quota.group,
            quota.range.unwrap_or((i64::MIN, i64::MAX)),
        );
        let total = rows
            .iter()
            .map(|row| row.weight)
            .fold(0, u64::saturating_add);
        let groups = [
            ("Sessions", Group::Session),
            ("By project", Group::Project),
            ("By model", Group::Model),
            ("By machine", Group::Machine),
        ]
        .map(|(label, group)| {
            style::tab(label, quota.group == group).on_click(cx.listener(move |this, _, _, cx| {
                this.quota.group = group;
                cx.notify();
            }))
        });
        let shown = rows
            .partition_point(|row| row.weight.saturating_mul(LEAST) >= total)
            .min(ROWS);
        let hidden = rows.len() - shown;
        v_flex()
            .child(h_flex().h(px(30.)).mb_1().gap_3().children(groups))
            .when(rows.is_empty(), |table| {
                table.child(
                    div()
                        .px_1()
                        .text_color(muted())
                        .child("No sessions used this plan in this time."),
                )
            })
            .children(
                rows.iter()
                    .take(shown)
                    .enumerate()
                    .filter_map(|(index, row)| self.quota_row(loaded, index, row, total, width)),
            )
            .when(hidden > 0, |table| {
                table.child(
                    div()
                        .px_1()
                        .text_color(muted())
                        .child(format!("{hidden} more with less")),
                )
            })
    }

    pub(super) fn quota_panel(&self, width: Pixels, cx: &Context<'_, Self>) -> Div {
        let page = v_flex()
            .size_full()
            .min_w_0()
            .child(self.navigation(cx))
            .child(self.quota_choices(cx));
        let Some(loaded) = &self.quota.loaded else {
            return page.child(
                div()
                    .p_3()
                    .text_color(muted())
                    .child("Reading every machine…"),
            );
        };
        let zone = TimeZone::system();
        let limits: Vec<_> = loaded
            .limits
            .iter()
            .filter(|limit| limit.provider == self.quota.provider)
            // Over weeks its many windows would hide the other lines.
            .filter(|limit| loaded.days <= 7 || limit.label != "5 hours")
            .collect();
        let importing: Vec<_> = loaded
            .machines
            .iter()
            .filter(|answer| answer.reply.as_ref().is_ok_and(|history| history.importing))
            .map(|answer| answer.name.as_str())
            .collect();
        let missing = loaded.machines.iter().filter_map(|answer| {
            let error = answer.reply.as_ref().err()?;
            let text = format!("{} is missing. {error}", answer.name);
            Some(problem(format!("quota-error-{}", answer.key), &text).text_color(muted()))
        });
        let content = v_flex()
            .pl_3()
            .pr_4()
            .py_3()
            .gap_2()
            .child(if limits.is_empty() {
                div()
                    .px_1()
                    .text_color(muted())
                    .child("No readings yet. Deck saves one every few minutes.")
            } else {
                v_flex()
                    .gap_3()
                    .child(self.quota_legend(&limits, &zone))
                    .child(self.quota_graph(loaded, &limits, width, &zone, cx))
            })
            .child(self.quota_range(loaded, &limits, &zone, cx))
            .child(self.quota_table(loaded, width, cx))
            .when(!importing.is_empty(), |page| {
                page.child(div().px_1().text_color(muted()).child(format!(
                    "Still reading older transcripts on {}, so sessions can be missing.",
                    importing.join(", ")
                )))
            })
            .children(missing)
            .child(div().px_1().text_xs().text_color(muted()).child(
                "Shares are estimates from each session's tokens, weighted by API prices. \
                Use outside these machines is not counted.",
            ));
        page.child(
            scrollable("quota", &self.quota.scroll, content)
                .on_mouse_move(cx.listener(|this, event, _, cx| this.quota_moved(event, cx)))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, _| this.quota.anchor = None),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(time: i64, percent: u8, resets: i64) -> Reading {
        Reading {
            time,
            percent,
            resets: Some(resets),
        }
    }

    #[test]
    fn a_rise_counts_what_was_used_across_resets() {
        let readings = [
            reading(0, 90, DAY),
            reading(10, 95, DAY),
            reading(20, 4, 8 * DAY),
            reading(30, 6, 8 * DAY),
            // Reset early by the vendor.
            reading(40, 1, 8 * DAY),
        ];
        assert_eq!(risen(&readings, (0, 100)), 5 + 4 + 2 + 1);
        assert_eq!(risen(&readings, (20, 30)), 2);
    }

    #[test]
    fn a_drag_covers_whole_hours_in_either_direction() {
        assert_eq!(hours(HOUR + 5, 3 * HOUR - 1), (HOUR, 3 * HOUR));
        assert_eq!(hours(3 * HOUR - 1, HOUR + 5), (HOUR, 3 * HOUR));
    }

    #[test]
    fn days_start_at_local_midnight() {
        let zone = TimeZone::fixed(jiff::tz::offset(-8));
        let found = midnights((0, 3 * DAY), 1, &zone);
        assert_eq!(found, [8 * HOUR, 8 * HOUR + DAY, 8 * HOUR + 2 * DAY]);
        assert_eq!(midnights((0, 3 * DAY), 2, &zone), [8 * HOUR + DAY]);
    }

    #[test]
    fn models_read_as_people_write_them() {
        assert_eq!(model_name(Some("claude-opus-5-6[1m]")), "Opus 5.6");
        assert_eq!(model_name(Some("claude-haiku-4-5-20251001")), "Haiku 4.5");
        assert_eq!(model_name(Some("claude-opus-5")), "Opus 5");
        assert_eq!(model_name(Some("gpt-6.3-astra")), "gpt-6.3-astra");
    }
}
