//! The "Connect to..." window: the hosts answering on the network, merged
//! with the ones this client has pinned, and an address to type. Choosing
//! one opens a window on that host (`open_host_window`) and closes this.
//!
//! Each row is one host key, with every address it answered from. What a
//! row shows is a hint for choosing; connecting goes through the same
//! handshake and pinned keys whichever way the host was found, and a host
//! chosen from a row must prove that row's key in the handshake.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use deck_protocol::PROTOCOL_VERSION;
use deck_protocol::secure::{Identity, key_to_hex};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Task, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};

use crate::hosts::{self, FoundHost};
use crate::style;
use crate::workspace::Target;

/// How long each look waits for answers, and the pause between looks.
const LOOK_WAIT: Duration = Duration::from_millis(700);
const LOOK_INTERVAL: Duration = Duration::from_secs(2);

/// Opens the host list.
pub(crate) fn open(cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(720.0), px(440.0)),
            cx,
        ))),
        app_id: cfg!(target_os = "linux").then(|| deck_protocol::paths::APP_ID.to_owned()),
        ..crate::workspace::window_options()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title(&deck_protocol::paths::window_title(
            "Connect",
            deck_protocol::paths::instance_name().as_deref(),
        ));
        cx.new(|cx| HostList::new(window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(error) = opened.await {
            tracing::error!(error = format!("{error:#}"), "could not open the host list");
        }
    })
    .detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowState {
    /// This machine's own host, which the client's first window shows.
    ThisMachine,
    /// A host with another protocol version, which would refuse to talk.
    NeedsUpdate(u32),
    /// Pinned: this machine has connected to it before.
    Paired,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    machine: String,
    key: String,
    addresses: Vec<String>,
    state: RowState,
    /// Whether it answered the latest look; a pinned host that did not is
    /// still listed, at its pinned address.
    answering: bool,
    /// Another Deck on this machine (its everyday host, seen from a dev
    /// client, whose key differs): it answered from this machine's own
    /// address.
    on_this_machine: bool,
}

/// The rows to show: every host that answered, then every pinned host that
/// did not, one row per key; this machine first, then the answering ones,
/// then by name.
fn rows(
    found: &[FoundHost],
    pinned: &BTreeMap<String, String>,
    own_key: Option<&str>,
    local_address: Option<IpAddr>,
) -> Vec<Row> {
    let mut rows: Vec<Row> = found
        .iter()
        .map(|host| {
            let key = key_to_hex(&host.announcement.public_key);
            let state = if own_key == Some(key.as_str()) {
                RowState::ThisMachine
            } else if host.announcement.protocol_version != PROTOCOL_VERSION {
                RowState::NeedsUpdate(host.announcement.protocol_version)
            } else if pinned.values().any(|pinned_key| *pinned_key == key) {
                RowState::Paired
            } else {
                RowState::New
            };
            let on_this_machine = state != RowState::ThisMachine
                && local_address.is_some_and(|local| {
                    host.addresses.iter().any(|address| {
                        address
                            .parse::<SocketAddr>()
                            .is_ok_and(|address| address.ip() == local)
                    })
                });
            Row {
                machine: host.announcement.machine.clone(),
                key,
                on_this_machine,
                addresses: host.addresses.clone(),
                state,
                answering: true,
            }
        })
        .collect();
    for (address, key) in pinned {
        match rows.iter_mut().find(|row| row.key == *key) {
            Some(row) => {
                if !row.addresses.contains(address) {
                    row.addresses.push(address.clone());
                }
            }
            None => rows.push(Row {
                machine: address.clone(),
                key: key.clone(),
                addresses: vec![address.clone()],
                state: RowState::Paired,
                answering: false,
                on_this_machine: false,
            }),
        }
    }
    rows.sort_by(|first, second| {
        (
            first.state != RowState::ThisMachine,
            !first.answering,
            &first.machine,
        )
            .cmp(&(
                second.state != RowState::ThisMachine,
                !second.answering,
                &second.machine,
            ))
    });
    rows
}

/// A typed address as one to connect to: a host name or IP address, with
/// Deck's port when none is given. An IPv6 address with a port goes in
/// brackets (`[fe80::1]:7711`).
fn typed_address(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    // Checked before the colon test below, which a bare IPv6 address would
    // pass as if it named a port.
    if let Ok(IpAddr::V6(address)) = text.parse::<IpAddr>() {
        return Some(SocketAddr::from((address, deck_protocol::discovery::port())).to_string());
    }
    if text.parse::<SocketAddr>().is_ok() || text.contains(':') {
        return Some(text.to_owned());
    }
    Some(format!("{text}:{}", deck_protocol::discovery::port()))
}

pub(crate) struct HostList {
    found: Vec<FoundHost>,
    pinned: BTreeMap<String, String>,
    /// This machine's key, unless its identity could not be read.
    own_key: Option<String>,
    /// This machine's address on the default route, to tell another Deck
    /// on this machine (a dev client's everyday host) by.
    local_address: Option<IpAddr>,
    /// Why the latest look failed, if it did.
    problem: Option<String>,
    address: Entity<InputState>,
    _look: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl HostList {
    fn new(window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let own_key = Identity::load_or_create().map_or_else(
            |error| {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not read this machine's identity"
                );
                None
            },
            |identity| Some(key_to_hex(identity.public_key())),
        );
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("host or address"));
        let subscriptions =
            vec![
                cx.subscribe_in(&address, window, |this, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.connect_typed(window, cx);
                    }
                }),
            ];
        // Looks again every few seconds while the window is open; dropping
        // the window drops this task.
        let look = cx.spawn_in(window, async move |this, cx| {
            loop {
                let found = cx
                    .background_executor()
                    .spawn(async { hosts::discover(LOOK_WAIT) })
                    .await;
                let pinned = crate::connection::pinned_hosts();
                let updated = this.update(cx, |this, cx| {
                    match found {
                        Ok(found) => {
                            this.found = found;
                            this.problem = None;
                        }
                        Err(error) => this.problem = Some(format!("{error:#}")),
                    }
                    match pinned {
                        Ok(pinned) => this.pinned = pinned,
                        Err(error) => {
                            tracing::warn!(
                                error = format!("{error:#}"),
                                "could not read the pinned hosts"
                            );
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    return;
                }
                cx.background_executor().timer(LOOK_INTERVAL).await;
            }
        });
        Self {
            found: Vec::new(),
            pinned: BTreeMap::new(),
            own_key,
            local_address: hosts::default_route_address().map(IpAddr::V4),
            problem: None,
            address,
            _look: look,
            _subscriptions: subscriptions,
        }
    }

    fn choose(row: &Row, window: &mut Window, cx: &mut App) {
        let target = if row.state == RowState::ThisMachine {
            Target::Local
        } else {
            Target::Remote {
                machine: row.machine.clone(),
                addresses: row.addresses.clone(),
                key: Some(row.key.clone()),
            }
        };
        crate::open_host_window(target, cx);
        window.remove_window();
    }

    fn connect_typed(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = self.address.read(cx).value().to_string();
        let Some(address) = typed_address(&text) else {
            return;
        };
        crate::open_host_window(
            Target::Remote {
                machine: address.clone(),
                addresses: vec![address],
                key: None,
            },
            cx,
        );
        window.remove_window();
    }
}

impl Render for HostList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let rows = rows(
            &self.found,
            &self.pinned,
            self.own_key.as_deref(),
            self.local_address,
        );
        let content = v_flex()
            .flex_1()
            .min_h_0()
            .p_3()
            .gap_2()
            .bg(cx.theme().background)
            .text_sm()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("Hosts on this network, and the ones this machine has connected to:"),
            )
            .when(rows.is_empty(), |list| {
                list.child(div().child("Looking for hosts..."))
            })
            .children(rows.into_iter().enumerate().map(|(index, row)| {
                let state = match row.state {
                    RowState::ThisMachine => "this machine".to_owned(),
                    RowState::NeedsUpdate(version) => {
                        format!("needs updating (protocol {version}, this is {PROTOCOL_VERSION})")
                    }
                    RowState::Paired if row.answering => "paired".to_owned(),
                    RowState::Paired => "paired, not answering".to_owned(),
                    RowState::New => "not paired yet".to_owned(),
                };
                let state = if row.on_this_machine {
                    format!("{state}; another Deck on this machine")
                } else {
                    state
                };
                let fingerprint = row.key.get(..16).unwrap_or(&row.key).to_owned();
                let address = row.addresses.first().cloned().unwrap_or_default();
                let refused = matches!(row.state, RowState::NeedsUpdate(_));
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().w(px(130.0)).flex_none().child(row.machine.clone()))
                    .child(div().w(px(160.0)).flex_none().child(address))
                    .child(
                        div()
                            .w(px(130.0))
                            .flex_none()
                            .text_color(cx.theme().muted_foreground)
                            .child(fingerprint),
                    )
                    .child(div().flex_1().min_w_0().child(state))
                    .child(
                        style::action(("connect-host", index))
                            .label(if row.state == RowState::ThisMachine {
                                "Show"
                            } else {
                                "Connect"
                            })
                            .xsmall()
                            .disabled(refused)
                            .on_click(move |_, window, cx| Self::choose(&row, window, cx)),
                    )
            }))
            .when_some(self.problem.clone(), |list, problem| {
                list.child(
                    div()
                        .text_color(style::error())
                        .child(format!("Could not look for hosts: {problem}")),
                )
            })
            .child(div().flex_1())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().child("Address:"))
                    .child(div().flex_1().child(Input::new(&self.address).small()))
                    .child(
                        style::primary("connect-typed", cx)
                            .label("Connect")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.connect_typed(window, cx);
                            })),
                    ),
            );
        style::page()
            .when(!crate::workspace::system_title_bar(window), |page| {
                page.child(style::title_bar(deck_protocol::paths::window_title(
                    "Connect",
                    deck_protocol::paths::instance_name().as_deref(),
                )))
            })
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use deck_protocol::discovery::Announcement;

    use super::*;

    fn found(key: u8, machine: &str, addresses: &[&str], protocol_version: u32) -> FoundHost {
        FoundHost {
            announcement: Announcement {
                machine: machine.to_owned(),
                public_key: vec![key; 32],
                port: 7711,
                protocol_version,
            },
            addresses: addresses
                .iter()
                .map(|address| (*address).to_owned())
                .collect(),
        }
    }

    #[test]
    fn rows_merge_found_and_pinned_hosts_by_key() {
        let own = key_to_hex(&[1; 32]);
        let pinned = BTreeMap::from([
            ("192.168.86.10:7711".to_owned(), key_to_hex(&[2; 32])),
            ("10.0.0.9:7711".to_owned(), key_to_hex(&[4; 32])),
        ]);
        let rows = rows(
            &[
                found(3, "zed", &["192.168.86.30:7711"], PROTOCOL_VERSION),
                found(2, "GLADOS", &["192.168.86.245:7711"], PROTOCOL_VERSION),
                found(1, "wintermute", &["192.168.86.246:7711"], PROTOCOL_VERSION),
                found(5, "old", &["192.168.86.50:7711"], PROTOCOL_VERSION - 1),
            ],
            &pinned,
            Some(&own),
            Some("192.168.86.246".parse().unwrap()),
        );
        let summary: Vec<(&str, RowState, bool)> = rows
            .iter()
            .map(|row| (row.machine.as_str(), row.state, row.answering))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("wintermute", RowState::ThisMachine, true),
                ("GLADOS", RowState::Paired, true),
                ("old", RowState::NeedsUpdate(PROTOCOL_VERSION - 1), true),
                ("zed", RowState::New, true),
                ("10.0.0.9:7711", RowState::Paired, false),
            ]
        );
        assert!(rows.iter().all(|row| !row.on_this_machine));
        // The pinned address is kept, after the one it answered from.
        assert_eq!(
            rows[1].addresses,
            vec!["192.168.86.245:7711", "192.168.86.10:7711"]
        );
    }

    #[test]
    fn another_deck_answering_from_this_machine_s_address_is_marked() {
        // A dev client (its own key) sees this machine's everyday host.
        let rows = rows(
            &[found(
                7,
                "wintermute",
                &["192.168.86.246:7711"],
                PROTOCOL_VERSION,
            )],
            &BTreeMap::new(),
            Some(&key_to_hex(&[1; 32])),
            Some("192.168.86.246".parse().unwrap()),
        );
        assert_eq!(rows[0].state, RowState::New);
        assert!(rows[0].on_this_machine);
    }

    #[test]
    fn a_typed_address_gets_deck_s_port_unless_it_has_one() {
        let port = if std::env::var_os("DECK_NETWORK_DEV").is_some() {
            7712
        } else {
            7711
        };
        assert_eq!(typed_address(" glados "), Some(format!("glados:{port}")));
        assert_eq!(
            typed_address("192.168.86.245"),
            Some(format!("192.168.86.245:{port}"))
        );
        assert_eq!(typed_address("glados:7712"), Some("glados:7712".to_owned()));
        assert_eq!(
            typed_address("[fe80::1]:7711"),
            Some("[fe80::1]:7711".to_owned())
        );
        assert_eq!(typed_address("fe80::1"), Some(format!("[fe80::1]:{port}")));
        assert_eq!(typed_address("  "), None);
    }
}
