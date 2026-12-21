//! Account limits from the session machine. Never infer plan usage from the
//! number of tokens in the conversation.
use super::{Command, Conversation, Peer, Reply, style};
use deck_protocol::{control::UsageLimit, live::Provider};
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, PathBuilder, Styled as _, Task,
    assets::IconName, canvas, div, point, px,
};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Usage {
    refresh: Option<Task<()>>,
    meters: Vec<Meter>,
    error: Option<String>,
}

struct Meter {
    percent: u8,
    tooltip: String,
}

impl Meter {
    fn new(limit: &UsageLimit) -> Self {
        let mut tooltip = format!("{}: {}% used", limit.label, limit.percent);
        if let Some(time) = limit
            .resets
            .and_then(|s| jiff::Timestamp::from_second(s).ok())
        {
            let local = jiff::tz::TimeZone::system().to_datetime(time);
            tooltip.push_str(&local.strftime(", resets %b %-d, %Y at %H:%M").to_string());
        }
        Self {
            percent: limit.percent,
            tooltip,
        }
    }
}

impl Usage {
    pub(super) fn refresh(
        &mut self,
        peer: &Peer,
        claude: bool,
        cx: &mut Context<'_, Conversation>,
    ) {
        if self.refresh.is_some() {
            return;
        }
        let peer = peer.clone();
        let provider = if claude {
            Provider::Claude
        } else {
            Provider::Codex
        };
        self.refresh = Some(cx.spawn(async move |this, cx| {
            let query = cx
                .background_executor()
                .spawn(async move {
                    let Reply::Usage(reading) = peer.connect()?.call(Command::Usage(provider))?
                    else {
                        anyhow::bail!("unexpected usage reply");
                    };
                    Ok::<_, anyhow::Error>(reading)
                })
                .await;
            let Ok(delay) = this.update(cx, |chat, cx| {
                let usage = &mut chat.usage;
                let delay = match query {
                    Ok(Some((limits, seconds))) => {
                        usage.meters = limits.iter().map(Meter::new).collect();
                        usage.error = None;
                        seconds.clamp(1, 601)
                    }
                    Ok(None) => return 2,
                    Err(error) => {
                        let message = format!("{provider:?} usage unavailable: {error}");
                        if usage.error.as_ref() != Some(&message) {
                            tracing::warn!(%error, ?provider,"reading plan usage");
                        }
                        usage.error = Some(message);
                        usage.meters.clear();
                        60
                    }
                };
                cx.notify();
                delay
            }) else {
                return;
            };
            // Invalidate only. An invisible tab has no reason to query again.
            cx.background_executor()
                .timer(Duration::from_secs(delay))
                .await;
            let _closed = this.update(cx, |chat, cx| {
                chat.usage.refresh = None;
                cx.notify();
            });
        }));
    }

    pub(super) fn buttons(
        &self,
        claude: bool,
        cx: &App,
    ) -> Vec<gpui_kit::component::button::Button> {
        let url = if claude {
            "https://claude.ai/settings/usage"
        } else {
            "https://chatgpt.com/codex/settings/usage"
        };
        if self.meters.is_empty() {
            let label = self
                .error
                .as_deref()
                .unwrap_or("Checking plan usage")
                .to_owned();
            return vec![
                style::icon_button(cx, "usage", IconName::ExternalLink, "Open plan usage")
                    .tooltip(label)
                    .on_click(move |_, _, cx| cx.open_url(url)),
            ];
        }
        self.meters
            .iter()
            .enumerate()
            .map(|(index, meter)| {
                let color = if meter.percent >= 90 {
                    style::error()
                } else {
                    style::accent()
                };
                style::icon_action(cx, ("usage", index))
                    .child(pie(meter.percent, color))
                    .accessibility_label(meter.tooltip.clone())
                    .tooltip(meter.tooltip.clone())
                    .on_click(move |_, _, cx| cx.open_url(url))
            })
            .collect()
    }
}

pub(super) fn pie(percent: u8, color: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .size(px(16.))
        .rounded_full()
        .border_1()
        .border_color(style::muted())
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    if percent == 0 {
                        return;
                    }
                    let center = bounds.center();
                    let radius = bounds.size.width * 0.5;
                    let mut path = PathBuilder::fill();
                    path.move_to(center);
                    for step in 0..=percent {
                        let angle = f32::from(step) * std::f32::consts::TAU / 100.;
                        path.line_to(center + point(radius * angle.sin(), -radius * angle.cos()));
                    }
                    path.close();
                    match path.build() {
                        Ok(shape) => window.paint_path(shape, color),
                        Err(error) => tracing::warn!(?error, "drawing usage meter"),
                    }
                },
            )
            .size_full(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_reset_is_never_shown_as_the_epoch() {
        let mut limit = UsageLimit {
            label: "Fable".into(),
            percent: 0,
            resets: None,
        };
        assert_eq!(Meter::new(&limit).tooltip, "Fable: 0% used");
        limit.resets = Some(1_798_178_400);
        let tooltip = Meter::new(&limit).tooltip;
        assert!(tooltip.contains("resets Dec") && tooltip.contains("2026 at"));
    }
}
