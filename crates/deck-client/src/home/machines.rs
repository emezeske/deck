//! The client's machine tree. Expansion follows machine keys and project
//! ids across directory refreshes, including renames and reordering.
use super::style::{Indicator, icon_button};
use super::{Home, Place, participants, style};
use deck_protocol::control::{Directory, Machine, Session};
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, h_flex, tooltip::Tooltip, v_flex};
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Branch {
    Machine(String),
    Project(String, Option<String>),
}

fn machines(directory: &Directory) -> impl Iterator<Item = (&Machine, bool)> {
    std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    )
}

struct Group<'a> {
    branch: Branch,
    name: &'a str,
    sessions: Vec<&'a Session>,
}

fn groups(machine: &Machine) -> Vec<Group<'_>> {
    let mut sessions = BTreeMap::<_, Vec<_>>::new();
    for checkout in &machine.projects {
        sessions
            .entry(Some(checkout.project.id.as_str()))
            .or_default();
    }
    sessions.entry(None).or_default();
    for session in &machine.sessions {
        sessions
            .entry(session.project.as_deref())
            .or_default()
            .push(session);
    }
    let mut groups = Vec::new();
    for (id, sessions) in sessions {
        let name = id.map_or(deck_protocol::paths::GENERAL_LABEL, |id| {
            machine
                .projects
                .iter()
                .find(|item| item.project.id == id)
                .map_or("Unknown project", |item| item.project.name.as_str())
        });
        groups.push(Group {
            branch: Branch::Project(machine.key.clone(), id.map(str::to_owned)),
            name,
            sessions,
        });
    }
    groups.sort_by_key(|group| (matches!(group.branch, Branch::Project(_, None)), group.name));
    groups
}

fn all_branches(directory: &Directory) -> BTreeSet<Branch> {
    let mut branches = BTreeSet::new();
    for (machine, _) in machines(directory) {
        branches.insert(Branch::Machine(machine.key.clone()));
        branches.extend(groups(machine).into_iter().map(|g| g.branch));
    }
    branches
}

fn node_icon(icon: IconName, online: bool) -> Div {
    let indicator = if online {
        Indicator::Online
    } else {
        Indicator::Offline
    };
    style::icon(Icon::new(icon).size_4(), Some(indicator))
}

fn arrow(closed: bool) -> Icon {
    Icon::new(if closed {
        IconName::ChevronRight
    } else {
        IconName::ChevronDown
    })
    .size_4()
    .text_color(style::muted())
}

impl Home {
    fn toggle(&mut self, branch: &Branch, cx: &mut Context<'_, Self>) {
        if !self.collapsed.remove(branch) {
            self.collapsed.insert(branch.clone());
        }
        cx.notify();
    }

    fn machine_header(
        &self,
        directory: &Directory,
        index: usize,
        machine: &Machine,
        online: bool,
        cx: &Context<'_, Self>,
    ) -> Div {
        let branch = Branch::Machine(machine.key.clone());
        let closed = self.collapsed.contains(&branch);
        let presence = if index == 0 {
            "Local"
        } else if online {
            "Online"
        } else {
            "Offline"
        };
        let target = participants::target(directory, machine);
        let name = machine.name.clone();
        h_flex()
            .h(px(28.))
            .gap_1()
            .child(
                h_flex()
                    .id(("toggle-host", index))
                    .size_6()
                    .justify_center()
                    .map(|row| style::row(row, false))
                    .child(arrow(closed))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if closed {
                            "Expand machine"
                        } else {
                            "Collapse machine"
                        })
                        .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(&branch, cx))),
            )
            .child(
                h_flex()
                    .id(("host", index))
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .h_full()
                    .child(node_icon(IconName::Monitor, online))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    .tooltip(move |window, cx| {
                        Tooltip::new(format!("{name} ({presence})")).build(window, cx)
                    })
                    .when(!online, |row| row.text_color(style::muted()))
                    .when_some(target, |row, host| {
                        row.cursor_pointer()
                            .hover(|row| row.text_color(style::accent()))
                            .on_click(move |_, _, cx| crate::open_host_window(host.clone(), cx))
                    }),
            )
    }

    fn session_row(&self, directory: &Directory, machine: &Machine, session: &Session) -> Div {
        let key = format!("{}/{}", machine.key, session.id.0);
        h_flex()
            .ml(px(60.))
            .h(px(26.))
            .pl_1()
            .rounded_sm()
            .hover(|row| row.bg(style::hover()))
            .child(
                self.people
                    .label(directory, &key, format!("session-{key}"), Place::Machine),
            )
    }

    pub(super) fn machines(&self, directory: &Directory, cx: &Context<'_, Self>) -> Div {
        let toolbar = style::header()
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Machines"),
            )
            .child(
                icon_button(cx, "expand", IconName::ChevronsUpDown, "Expand all").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.collapsed.clear();
                        cx.notify();
                    }),
                ),
            )
            .child(
                icon_button(cx, "collapse", IconName::ChevronsDownUp, "Collapse all").on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(directory) = &this.directory {
                            this.collapsed = all_branches(directory);
                            cx.notify();
                        }
                    }),
                ),
            )
            .child(
                icon_button(cx, "connect", IconName::Plus, "Connect to a machine")
                    .on_click(|_, _, cx| crate::host_list::open(cx)),
            );
        let mut tree = v_flex().pl_2().pr_4().py_2().gap_2();
        for (index, (machine, online)) in machines(directory).enumerate() {
            let mut section = v_flex()
                .flex_none()
                .child(self.machine_header(directory, index, machine, online, cx));
            if !self
                .collapsed
                .contains(&Branch::Machine(machine.key.clone()))
            {
                for (number, group) in groups(machine).into_iter().enumerate() {
                    let closed = self.collapsed.contains(&group.branch);
                    let checkout = match &group.branch {
                        Branch::Project(_, Some(id)) => machine
                            .projects
                            .iter()
                            .find(|p| p.project.id == *id)
                            .cloned(),
                        _ => None,
                    };
                    let target = participants::target(directory, machine);
                    let branch = group.branch;
                    section = section.child(
                        h_flex()
                            .id(SharedString::from(format!("project-{index}-{number}")))
                            .h(px(26.))
                            .ml_6()
                            .pl_1()
                            .gap_2()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(style::muted())
                            .hover(|row| row.bg(style::hover()).text_color(style::foreground()))
                            .child(
                                div()
                                    .id(SharedString::from(format!("fold-{index}-{number}")))
                                    .child(arrow(closed))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle(&branch, cx);
                                    })),
                            )
                            .child(node_icon(IconName::Folder, online))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(group.name.to_owned()),
                            )
                            .when_some(
                                target.clone().zip(checkout.as_ref()),
                                |row, (host, item)| {
                                    let id = item.project.id.clone();
                                    row.child(
                                        icon_button(
                                            cx,
                                            SharedString::from(format!(
                                                "new-worktree-{index}-{number}"
                                            )),
                                            IconName::GitFork,
                                            "New worktree",
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                cx.stop_propagation();
                                                crate::worktree::prompt(
                                                    host.clone(),
                                                    id.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ),
                                    )
                                },
                            )
                            .when_some(target, |row, host| {
                                row.on_click(move |_, _, cx| {
                                    crate::open_scoped(host.clone(), None, checkout.clone(), cx);
                                })
                            }),
                    );
                    if !closed {
                        for session in group.sessions {
                            section = section.child(self.session_row(directory, machine, session));
                        }
                    }
                }
            }
            tree = tree.child(section);
        }
        v_flex()
            .w(px(300.))
            .max_w(gpui_kit::relative(0.32))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(style::border())
            .child(toolbar)
            .child(style::scrollable("machines", &self.machine_scroll, tree))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::{
        SurfaceIcon, SurfaceId,
        control::{Checkout, Peer, Project},
    };

    fn checkout(id: &str, name: &str) -> Checkout {
        Checkout {
            path: String::new(),
            project: Project {
                id: id.into(),
                name: name.into(),
                remote: None,
                worktree: String::new(),
            },
        }
    }

    #[test]
    fn tree_groups_tabs_in_session_order_and_folds_by_identity() {
        let tab = |id, project: Option<&str>| Session {
            id: SurfaceId(id),
            icon: SurfaceIcon::Terminal,
            title: String::new(),
            directory: String::new(),
            project: project.map(str::to_owned),
            state: "running".into(),
        };
        let mut directory = Directory {
            local: Machine {
                key: "a".into(),
                projects: vec![checkout("1", "zeta"), checkout("2", "audio")],
                sessions: vec![
                    tab(1, None),
                    tab(4, Some("1")),
                    tab(3, Some("2")),
                    tab(2, Some("1")),
                ],
                ..Machine::default()
            },
            peers: vec![Peer {
                address: None,
                online: false,
                seen: None,
                machine: Machine {
                    key: "b".into(),
                    projects: vec![checkout("1", "zeta")],
                    sessions: vec![tab(1, Some("1"))],
                    ..Machine::default()
                },
            }],
        };
        let tree = groups(&directory.local);
        assert_eq!(
            tree.iter().map(|g| g.name).collect::<Vec<_>>(),
            ["audio", "zeta", "general"]
        );
        assert_eq!(
            tree[1].sessions.iter().map(|s| s.id.0).collect::<Vec<_>>(),
            [4, 2]
        );
        let mut closed = all_branches(&directory);
        assert_eq!(closed.len(), 7);
        assert!(closed.remove(&tree[1].branch));
        directory.local.projects[0].project.name = "app".into();
        directory.local.sessions.reverse();
        assert!(!closed.contains(&groups(&directory.local)[0].branch));
        assert!(closed.contains(&groups(&directory.peers[0].machine)[0].branch));
    }

    #[test]
    fn search_filters_group_by_project_id_and_distinguish_equal_names() {
        let directory = Directory {
            local: Machine {
                name: "desktop".into(),
                projects: vec![checkout("1", "audio"), checkout("2", "deck")],
                ..Machine::default()
            },
            peers: vec![Peer {
                address: None,
                online: false,
                seen: None,
                machine: Machine {
                    name: "laptop".into(),
                    projects: vec![checkout("3", "audio"), checkout("2", "deck")],
                    ..Machine::default()
                },
            }],
        };
        let labels = super::super::search::projects(&directory);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels["1"], "audio/desktop");
        assert_eq!(labels["2"], "deck");
        assert_eq!(labels["3"], "audio/laptop");
    }
}
