//! Compact Git decorations and actions scoped to a reviewed set of files.
use super::{
    Change, Commit, Context, IconName, Repository, Request, Status, Tooltip, Window, div, h_flex,
    px, style,
};
use gpui_kit::component::Disableable as _;
use gpui_kit::{
    Div, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _,
};

// Git's short decorations can put several branch tips and tags at the
// same commit. Keep main visible beside the current branch and reveal
// every ref on hover. A remote tracking branch alone is not local main.
#[derive(Debug, PartialEq)]
struct Tip<'a> {
    label: &'a str,
    /// Index into `kinds`: 0 local branch, 1 remote branch, 2 tag.
    kind: usize,
    /// The label is the checked-out branch (`HEAD -> label`).
    current: bool,
    kinds: [bool; 3],
    also_main: bool,
}

fn summary<'a>(refs: &'a str, status: &Status) -> Option<Tip<'a>> {
    let mut kinds = [false; 3];
    let mut has_main = false;
    let mut label = None;
    let mut priority = usize::MAX;
    let mut current = false;
    for name in refs.split(", ").filter(|name| !name.is_empty()) {
        let head = name.strip_prefix("HEAD -> ");
        let (kind, text) = if let Some(branch) = head {
            (0, branch)
        } else if let Some(tag) = name.strip_prefix("tag: ") {
            (2, tag)
        } else if status.remotes.iter().any(|remote| remote == name) || name.ends_with("/HEAD") {
            (1, name)
        } else {
            (0, name)
        };
        has_main |= kind == 0 && text == "main";
        if kind < priority || head.is_some() {
            priority = kind;
            label = Some(text);
            current = head.is_some();
        }
        kinds[kind] = true;
    }
    let label = label?;
    Some(Tip {
        label,
        kind: priority,
        current,
        kinds,
        also_main: has_main && label != "main",
    })
}

pub(super) fn decorations(
    commit: &Commit,
    status: &Status,
) -> Option<impl gpui_kit::IntoElement + use<>> {
    let Tip {
        label,
        kind,
        current,
        kinds,
        also_main,
    } = summary(&commit.refs, status)?;
    let hint = commit.refs.replace(", ", "\n");
    // The checked-out branch takes the accent so it stays distinct from
    // other local branches, such as main, at the same commit.
    let branch = style::tone(114);
    let colors = [branch, style::tone(177), style::tone(222)];
    let first = if current {
        style::accent()
    } else {
        colors[kind]
    };
    // Dots flag the other kinds of ref at this commit; the tooltip names them.
    let dots = colors
        .into_iter()
        .zip(kinds)
        .enumerate()
        .filter(|&(index, (_, present))| present && index != kind)
        .map(|(_, (color, _))| div().size(px(7.)).flex_none().rounded_full().bg(color))
        .collect::<Vec<_>>();
    // Each ref is its own segment of one pill, so adjacent names keep their
    // own colors. Rounding goes on the outer ends because GPUI clips
    // children to a rectangle, not to the parent's rounded corners.
    let segment = |color: gpui_kit::Hsla| {
        h_flex()
            .px_1()
            .gap_1()
            .bg(color.opacity(0.16))
            .text_color(color)
    };
    let mut primary = segment(first)
        .min_w_0()
        .rounded_l_md()
        .child(div().min_w_0().truncate().child(label.to_owned()));
    let main = if also_main {
        Some(
            segment(branch)
                .flex_none()
                .rounded_r_md()
                .child("main")
                .children(dots),
        )
    } else {
        primary = primary.rounded_r_md().children(dots);
        None
    };
    Some(
        h_flex()
            .id(SharedString::from(format!("refs-{}", commit.id)))
            .max_w(px(if also_main { 186. } else { 140. }))
            .flex_none()
            .text_xs()
            .child(primary)
            .children(main)
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
    )
}

impl Repository {
    pub(super) fn discard_button(
        &self,
        path: Option<String>,
        blocked: bool,
        cx: &Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement + use<> {
        let revision = self.status.revision.clone();
        let (id, label) = match &path {
            Some(name) => (
                format!("discard-file-{name}"),
                "Discard unstaged changes to this file",
            ),
            None => ("discard-all".to_owned(), "Discard all unstaged changes"),
        };
        style::icon_button(cx, SharedString::from(id), IconName::Undo2, label)
            .disabled(blocked)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.confirm_discard(path.clone(), false, &revision, window, cx);
            }))
    }

    pub(super) fn group_actions(&self, line: Div, tracked: bool, cx: &Context<'_, Self>) -> Div {
        let blocked = self.busy
            || self.status.revision.is_empty()
            || self.status.files.iter().any(|f| f.conflict);
        let mut line = line.child(div().flex_1());
        if tracked {
            line = line.child(self.discard_button(None, blocked, cx));
        }
        line.child(
            style::icon_button(
                cx,
                "stage-all",
                IconName::Plus,
                "Stage all changes, including untracked files",
            )
            .disabled(blocked)
            .on_click(cx.listener(|this, _, _, cx| this.change(Change::StageAll, cx))),
        )
    }

    pub(super) fn confirm_discard(
        &self,
        path: Option<String>,
        delete: bool,
        revision: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (title, action, detail) = match &path {
            Some(name) if delete => (
                "Delete untracked file?",
                "Delete",
                format!("Permanently delete {name}? Git has no saved copy."),
            ),
            Some(name) => (
                "Discard unstaged changes?",
                "Discard",
                format!("Restore {name} from the index. Any staged changes will be kept."),
            ),
            None => {
                let files = self
                    .status
                    .files
                    .iter()
                    .filter(|file| !matches!(file.work, '.' | '?'))
                    .map(|file| file.path.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    "Discard all unstaged changes?",
                    "Discard",
                    format!(
                        "Restore these files from the index? Staged changes and untracked files will be kept.\n\n{files}"
                    ),
                )
            }
        };
        let weak = cx.weak_entity();
        let revision = revision.to_owned();
        style::confirm(
            title,
            action,
            move || div().child(detail.clone()),
            window,
            cx,
            move |_, cx| {
                let _closed = weak.update(cx, |this, cx| {
                    if this.busy || this.status.revision != revision {
                        this.notice = "Repository changed. Review the files again.".into();
                        cx.notify();
                        return;
                    }
                    this.request(
                        Request::Apply {
                            revision,
                            change: Change::Discard(path),
                        },
                        cx,
                    );
                });
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_tip_can_represent_local_remote_and_tag() {
        let status = Status {
            remotes: vec!["origin/main".into()],
            ..Status::default()
        };
        assert_eq!(
            summary("tag: v1, origin/main, local, HEAD -> main", &status),
            Some(Tip {
                label: "main",
                kind: 0,
                current: true,
                kinds: [true, true, true],
                also_main: false
            })
        );
        assert_eq!(
            summary("tag: v1, origin/main, main", &status),
            Some(Tip {
                label: "main",
                kind: 0,
                current: false,
                kinds: [true, true, true],
                also_main: false
            })
        );
        assert_eq!(summary("", &status), None);
    }

    #[test]
    fn task_branch_shows_local_main_only_when_their_tips_coincide() {
        let status = Status {
            remotes: vec!["origin/main".into()],
            ..Status::default()
        };
        for refs in [
            "HEAD -> deck/pitchtrack, main",
            "main, HEAD -> deck/pitchtrack",
        ] {
            let tip = summary(refs, &status).unwrap();
            assert_eq!(tip.label, "deck/pitchtrack");
            assert!(tip.current);
            assert!(tip.also_main);
        }
        assert!(
            !summary("HEAD -> deck/pitchtrack, origin/main", &status)
                .unwrap()
                .also_main
        );
    }
}
