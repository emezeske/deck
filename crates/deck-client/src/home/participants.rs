//! Resolve chat addresses against the current directory. Only an exact
//! machine key and surface id can open a tab, even after a rename.
use super::style;
use crate::{assets, workspace::Target};
use deck_protocol::{
    SurfaceIcon, SurfaceId,
    control::{Directory, Machine, Message, Participant},
};
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Icon, h_flex, tooltip::Tooltip, v_flex};
use gpui_kit::{
    App, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, svg,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::ops::Range;

#[derive(Clone)]
pub(super) struct Destination {
    target: Target,
    session: Option<SurfaceId>,
}

impl Destination {
    pub(super) fn open(&self, cx: &mut App) {
        crate::open_at(self.target.clone(), self.session, cx);
    }
}

#[derive(Clone)]
struct Person {
    title: String,
    location: String,
    icon: Option<SurfaceIcon>,
    destination: Option<Destination>,
    accepts_dm: bool,
    status: String,
}

impl Person {
    fn sidebar_hint(&self) -> String {
        if self.activity() == Some(style::Indicator::Failed) {
            return format!(
                "{} failed. Try Restart session on its tab. If it never started, open a new tab.",
                self.title
            );
        }
        format!("{} ({})", self.title, self.status)
    }

    fn link(&self, place: Place) -> Option<&Destination> {
        match place {
            Place::Machine | Place::ShortSender | Place::RoomSender => self.destination.as_ref(),
            Place::Sidebar | Place::Heading | Place::ShortHeading | Place::Suggestion => None,
        }
    }

    fn is_agent(&self) -> bool {
        matches!(
            self.icon,
            Some(SurfaceIcon::ClaudeCode | SurfaceIcon::Codex)
        )
    }

    fn activity(&self) -> Option<style::Indicator> {
        crate::fleet::indicator(self.icon?, &self.status)
    }

    fn tab(
        participant: Participant,
        destination: Option<Destination>,
        state: Option<&str>,
    ) -> Self {
        // An offline agent can receive queued messages after it reconnects.
        let accepts_dm = matches!(
            participant.icon,
            SurfaceIcon::ClaudeCode | SurfaceIcon::Codex
        ) && state.is_some_and(|state| state != "ended");
        let status = match state {
            None => "Closed",
            Some(_) if destination.is_none() => "Offline",
            Some(state) => state,
        };
        let location =
            deck_protocol::paths::location(participant.project.as_deref(), &participant.machine);
        let title = if participant.title.trim().is_empty() {
            assets::application(participant.icon).to_owned()
        } else {
            participant.title
        };
        Self {
            title,
            location,
            icon: Some(participant.icon),
            destination,
            accepts_dm,
            status: status.to_owned(),
        }
    }
}

#[derive(Default)]
pub(super) struct People {
    people: BTreeMap<String, Person>,
    /// By address. Covers what an agent's state does not say.
    badges: HashMap<String, style::Indicator>,
}

#[derive(Clone, Copy)]
pub(super) enum Place {
    Machine,
    Sidebar,
    Heading,
    ShortHeading,
    ShortSender,
    RoomSender,
    Suggestion,
}

pub(super) fn target(directory: &Directory, machine: &Machine) -> Option<Target> {
    if machine.key == directory.local.key {
        return Some(Target::Local);
    }
    let peer = directory
        .peers
        .iter()
        .find(|p| p.online && p.machine.key == machine.key)?;
    Some(Target::Remote {
        machine: machine.name.clone(),
        addresses: vec![peer.address?.to_string()],
        key: Some(machine.key.clone()),
    })
}

impl People {
    pub(super) fn new(directory: &Directory, archived: &BTreeMap<String, Participant>) -> Self {
        let mut people = BTreeMap::new();
        for (address, participant) in archived {
            people.insert(
                address.clone(),
                Person::tab(participant.clone(), None, None),
            );
        }
        for machine in std::iter::once(&directory.local)
            .chain(directory.peers.iter().map(|peer| &peer.machine))
        {
            let open = target(directory, machine);
            people.insert(
                format!("{}/owner", machine.key),
                Person {
                    title: deck_protocol::control::HUMAN_TITLE.to_owned(),
                    accepts_dm: true,
                    location: machine.name.clone(),
                    icon: None,
                    destination: open.clone().map(|target| Destination {
                        target,
                        session: None,
                    }),
                    status: if open.is_some() {
                        String::new()
                    } else {
                        "Offline".into()
                    },
                },
            );
            for session in &machine.sessions {
                let participant = machine.participant(session);
                let destination = open.clone().map(|target| Destination {
                    target,
                    session: Some(session.id),
                });
                people.insert(
                    participant.address.clone(),
                    Person::tab(participant, destination, Some(&session.state)),
                );
            }
        }
        let mut counts = BTreeMap::new();
        for person in people.values() {
            *counts
                .entry((person.location.clone(), person.title.clone()))
                .or_insert(0usize) += 1;
        }
        for (address, person) in &mut people {
            if counts
                .get(&(person.location.clone(), person.title.clone()))
                .is_some_and(|count| *count > 1)
                && let Some((_, id)) = address.split_once('/')
                && id != "owner"
            {
                person.title = format!("{} #{id}", person.title);
            }
        }
        Self {
            people,
            badges: HashMap::new(),
        }
    }

    pub(super) fn set_badges(&mut self, badges: &crate::fleet::Badges) {
        self.badges = badges
            .iter()
            .map(|((machine, session), badge)| (format!("{machine}/{}", session.0), *badge))
            .collect();
    }

    /// How to open a session's tab, unless its machine is offline.
    pub(super) fn destination(&self, address: &str) -> Option<Destination> {
        self.people.get(address)?.destination.clone()
    }

    pub(super) fn can_dm(&self, address: &str) -> bool {
        self.people
            .get(address)
            .is_some_and(|person| person.accepts_dm)
    }

    pub(super) fn label(
        &self,
        directory: &Directory,
        address: &str,
        id: String,
        place: Place,
    ) -> impl IntoElement {
        let person = self.people.get(address).cloned().unwrap_or_else(|| {
            let (key, number) = address.split_once('/').unwrap_or((address, "?"));
            Person {
                title: if number == "owner" {
                    deck_protocol::control::HUMAN_TITLE.into()
                } else {
                    format!("Session #{number}")
                },
                location: directory
                    .machine(key)
                    .map_or_else(|_| key.chars().take(8).collect(), |m| m.name.clone()),
                icon: None,
                destination: None,
                accepts_dm: false,
                status: "Unavailable".into(),
            }
        });
        let machine = matches!(place, Place::Machine);
        let sender = matches!(
            place,
            Place::ShortSender | Place::RoomSender | Place::Suggestion
        );
        let compact = matches!(place, Place::ShortHeading);
        let link = person.link(place).cloned();
        let sidebar = matches!(place, Place::Machine | Place::Sidebar);
        let idle = person.status == "idle" || person.status == "online";
        let activity = if !sidebar {
            None
        } else if idle {
            self.badges.get(address).copied()
        } else {
            person.activity()
        };
        let hint = if sidebar && person.is_agent() {
            person.sidebar_hint()
        } else if (sender || compact) && person.destination.is_none() && !person.status.is_empty() {
            format!("{}/{} ({})", person.title, person.location, person.status)
        } else if sender || compact {
            format!("{}/{}", person.title, person.location)
        } else {
            person.title.clone()
        };
        let show_status =
            !person.status.is_empty() && (person.destination.is_none() || person.status == "ended");
        let title = div()
            .min_w_0()
            .truncate()
            .child(person.title)
            .when(sender && link.is_some(), |label| {
                label.text_color(style::accent())
            });
        let detail = h_flex()
            .min_w_0()
            .gap_2()
            .text_xs()
            .text_color(style::muted())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(!sender, gpui_kit::Styled::flex_1)
                    .child(person.location),
            )
            .when(show_status && !sender, |row| {
                row.child(div().flex_none().child(person.status))
            });
        let content = if sender { h_flex().gap_2() } else { v_flex() };
        h_flex()
            .id(SharedString::from(id))
            .gap_2()
            .min_w_0()
            .when(!sender && !compact, gpui_kit::Styled::flex_1)
            .when(compact, gpui_kit::Styled::w_full)
            .children(person.icon.map(|icon| {
                style::icon(
                    svg()
                        .path(assets::icon_path(icon))
                        .size_full()
                        .text_color(assets::icon_color(icon)),
                    activity,
                )
            }))
            .when(person.icon.is_none() && !sender, |row| {
                let icon = if address.ends_with("/owner") {
                    IconName::CircleUser
                } else {
                    IconName::Bot
                };
                row.child(style::icon(
                    Icon::new(icon).size_4().text_color(style::muted()),
                    None,
                ))
            })
            .child(
                content
                    .min_w_0()
                    .when(!sender, gpui_kit::Styled::flex_1)
                    .child(title)
                    .when(
                        matches!(
                            place,
                            Place::RoomSender | Place::Heading | Place::Sidebar | Place::Suggestion
                        ),
                        |content| content.child(detail),
                    ),
            )
            .when(activity == Some(style::Indicator::Failed), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(style::error())
                        .child("Failed"),
                )
            })
            .when(machine && person.destination.is_none(), |row| {
                row.text_color(style::muted())
            })
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .when_some(link, |row, destination| {
                row.cursor_pointer()
                    .hover(gpui_kit::Styled::underline)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        destination.open(cx);
                    })
            })
    }

    // In a replicated conversation "local" is relative to the sender.
    fn links(&self, directory: &Directory, message: &Message) -> Vec<(Range<usize>, Destination)> {
        if !message.text.contains('/') {
            return Vec::new();
        }
        let mut links = Vec::new();
        let mut offset = 0;
        // The sender resolved @mentions in order, omitting unknown names.
        // Only a complete list can pin each token to its original tab.
        let named = |word: &str| {
            deck_protocol::control::mention(word.trim_end()).is_some_and(|name| name != "everyone")
        };
        let complete = !message.mentions.is_empty()
            && message
                .text
                .split_whitespace()
                .filter(|word| named(word))
                .count()
                == message.mentions.len();
        let mut mentions = message.mentions.iter();
        for word in message.text.split_inclusive(char::is_whitespace) {
            let start = offset;
            offset += word.len();
            let resolved = if complete && named(word) {
                mentions.next()
            } else {
                None
            };
            if !word.contains('/') {
                continue;
            }
            let token = word
                .trim_end()
                .trim_matches(['(', ')', '[', ']', ',', '.', ':', '!', '?', '`', '"']);
            let Some((host, number)) = token.trim_start_matches('@').split_once('/') else {
                continue;
            };
            let address = if let Some(address) = resolved {
                address.clone()
            } else {
                let key = if host == "local" {
                    &message.origin
                } else if let Ok(machine) = directory.machine(host) {
                    &machine.key
                } else {
                    continue;
                };
                format!("{key}/{number}")
            };
            if let Some(destination) = self
                .people
                .get(&address)
                .and_then(|person| person.destination.clone())
                && let Some(index) = word.find(token)
            {
                let from = start + index;
                links.push((from..from + token.len(), destination));
            }
        }
        links
    }

    pub(super) fn body(
        &self,
        directory: &Directory,
        message: &Message,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement + use<> {
        let links = self.links(directory, message);
        let id = SharedString::from(message.id());
        let body = div().id(id.clone());
        let body = if links.is_empty() {
            body.child(SelectableText::new("text", message.text.clone()))
        } else {
            // Only resolved addresses get links. Chat is plain text, so even
            // a pasted HTML fragment must never turn into an image or URL.
            let ranges: Vec<_> = links.iter().map(|(range, _)| range.clone()).collect();
            // A peer going offline can change which tokens resolve. Never
            // dispatch a stale link index against a new destination list.
            let key = SharedString::from(format!("{id}-{ranges:?}"));
            let state = window.use_keyed_state(key, cx, |_, cx| {
                TextViewState::html(&linked_text(&message.text, &ranges), cx)
            });
            body.child(TextView::new(&state).selectable(true).on_link_click(
                move |url, event, _, cx| {
                    if crate::reading::activates_link(event)
                        && let Ok(index) = url.parse::<usize>()
                        && let Some((_, destination)) = links.get(index)
                    {
                        destination.open(cx);
                    }
                },
            ))
        };
        crate::reading::copyable(body)
    }
}

fn linked_text(text: &str, ranges: &[Range<usize>]) -> String {
    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\n', "<br>")
    }
    let mut html = String::new();
    let mut start = 0;
    for (index, range) in ranges.iter().enumerate() {
        html.push_str(&escape(&text[start..range.start]));
        write!(
            html,
            r#"<a href="{index}">{}</a>"#,
            escape(&text[range.clone()])
        )
        .expect("writing into a String cannot fail");
        start = range.end;
    }
    html.push_str(&escape(&text[start..]));
    html
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::{Checkout, Peer, Project, Session};

    #[test]
    fn chat_only_links_resolved_addresses_and_keeps_markup_literal() {
        let text = "See mac/7 & <img>\n<a>test</a>";
        assert_eq!(
            linked_text(text, std::slice::from_ref(&(4..9))),
            "See <a href=\"0\">mac/7</a> &amp; &lt;img&gt;<br>&lt;a&gt;test&lt;/a&gt;"
        );
    }

    #[test]
    fn conversation_labels_leave_navigation_to_the_row() {
        let directory = Directory {
            local: Machine {
                key: "desktop".into(),
                ..Machine::default()
            },
            peers: vec![],
        };
        let people = People::new(&directory, &BTreeMap::new());
        let owner = &people.people["desktop/owner"];
        assert_eq!(owner.title, "Captain");
        assert!(owner.link(Place::Sidebar).is_none());
        assert!(owner.link(Place::Heading).is_none());
        assert!(owner.link(Place::ShortHeading).is_none());
        assert!(owner.link(Place::RoomSender).is_some());
        assert!(owner.link(Place::ShortSender).is_some());
        assert!(owner.link(Place::Machine).is_some());
    }

    #[test]
    fn working_blocked_and_failed_agents_have_distinct_activity_indicators() {
        let mut person = Person {
            title: "Build".into(),
            location: "desktop".into(),
            icon: Some(SurfaceIcon::ClaudeCode),
            destination: Some(Destination {
                target: Target::Local,
                session: Some(SurfaceId(1)),
            }),
            accepts_dm: true,
            status: "working".into(),
        };
        assert_eq!(person.activity(), Some(style::Indicator::Working));
        person.icon = Some(SurfaceIcon::Codex);
        person.status = "approval".into();
        assert_eq!(person.activity(), Some(style::Indicator::Approval));
        person.status = "failed".into();
        assert!(person.sidebar_hint().contains("Restart session"));
        assert_eq!(person.activity(), Some(style::Indicator::Failed));
        for state in ["idle", "online", "waiting", "Offline", "ended", "Closed"] {
            person.status = state.into();
            assert_eq!(person.activity(), None);
        }
        person.status = "working".into();
        for icon in [SurfaceIcon::Terminal, SurfaceIcon::Neovim] {
            person.icon = Some(icon);
            assert_eq!(person.activity(), None);
        }
    }

    #[test]
    fn participant_links_follow_keys_through_renames_and_ignore_offline_tabs() {
        let session = |id| Session {
            id: SurfaceId(id),
            icon: SurfaceIcon::ClaudeCode,
            title: String::new(),
            directory: String::new(),
            project: Some("project-id".into()),
            state: "online".into(),
            awaits: None,
            seen: false,
        };
        let mut directory = Directory {
            local: Machine {
                key: "local-key".into(),
                name: "desktop".into(),
                sessions: vec![session(4)],
                ..Machine::default()
            },
            peers: vec![Peer {
                address: Some("127.0.0.1:7711".parse().unwrap()),
                online: true,
                seen: None,
                machine: Machine {
                    key: "peer-key".into(),
                    name: "mac".into(),
                    sessions: vec![session(4), session(7)],
                    projects: vec![Checkout {
                        path: String::new(),
                        project: Project {
                            id: "project-id".into(),
                            name: "deck".into(),
                            remote: None,
                            worktree: String::new(),
                        },
                    }],
                    ..Machine::default()
                },
            }],
        };
        let people = People::new(&directory, &BTreeMap::new());
        assert_eq!(people.people["peer-key/4"].title, "Claude Code #4");
        assert_eq!(people.people["peer-key/7"].title, "Claude Code #7");
        assert_eq!(people.people["peer-key/4"].location, "deck/mac");
        assert_eq!(people.people["local-key/4"].location, "desktop");
        let message = Message {
            origin: "peer-key".into(),
            sender: "peer-key/7".into(),
            sequence: 1,
            time: 0,
            to: "#global".into(),
            mentions: vec![],
            broadcast: vec![],
            text: "🚀 (@local/4), mac/owner and desktop/4. Ignore mac/404".into(),
        };
        let links = people.links(&directory, &message);
        assert_eq!(links.len(), 3);
        assert_eq!(&message.text[links[0].0.clone()], "@local/4");
        assert!(
            matches!(&links[0].1.target, Target::Remote {key: Some(key), ..} if key == "peer-key")
        );
        assert_eq!(links[0].1.session, Some(SurfaceId(4)));
        assert!(links[1].1.session.is_none());
        assert!(matches!(links[2].1.target, Target::Local));

        let broadcast = Message {
            text: "@everyone, check @local/4".into(),
            mentions: vec!["peer-key/4".into()],
            broadcast: vec!["local-key/4".into()],
            ..message.clone()
        };
        let links = people.links(&directory, &broadcast);
        assert_eq!(links.len(), 1);
        assert!(
            matches!(&links[0].1.target, Target::Remote {key: Some(key), ..} if key == "peer-key")
        );

        let peer = &mut directory.peers[0].machine;
        let old = peer.participant(&peer.sessions[0]);
        let archived = BTreeMap::from([(old.address.clone(), old)]);
        peer.sessions[0].title = "Review".into();
        let people = People::new(&directory, &archived);
        assert_eq!(people.people["peer-key/4"].title, "Review");
        assert_eq!(people.people["peer-key/7"].title, "Claude Code");
        let named = Message {
            text: "@everyone, check @mac/Review, please.".into(),
            mentions: vec!["peer-key/4".into()],
            broadcast: vec!["local-key/4".into()],
            ..message.clone()
        };
        let links = people.links(&directory, &named);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].1.session, Some(SurfaceId(4)));
        let peer = &mut directory.peers[0].machine;
        peer.sessions[0].title = "Other".into();
        peer.sessions[1].title = "Review".into();
        let people = People::new(&directory, &archived);
        let links = people.links(&directory, &named);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].1.session, Some(SurfaceId(4)));
        directory.peers[0].online = false;
        let people = People::new(&directory, &archived);
        assert_eq!(people.links(&directory, &message).len(), 1);
        assert_eq!(people.people["peer-key/4"].status, "Offline");
        assert!(people.can_dm("peer-key/4"));
        directory.peers[0].machine.sessions.clear();
        directory.peers[0].online = true;
        let people = People::new(&directory, &archived);
        assert_eq!(people.people["peer-key/4"].status, "Closed");
        assert!(!people.can_dm("peer-key/4"));
        assert!(people.people["peer-key/4"].destination.is_none());
    }
}
