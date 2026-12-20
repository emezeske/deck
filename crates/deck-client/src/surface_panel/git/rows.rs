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
// same commit. Keep one label in the row and reveal every ref on hover.
fn summary<'a>(refs: &'a str, status: &Status) -> Option<(&'a str, [bool; 3])> {
    let mut kinds = [false; 3];
    let mut label = None;
    let mut priority = usize::MAX;
    for name in refs.split(", ").filter(|name| !name.is_empty()) {
        let (kind, text) = if let Some(branch) = name.strip_prefix("HEAD -> ") {
            (0, branch)
        } else if let Some(tag) = name.strip_prefix("tag: ") {
            (2, tag)
        } else if status.remotes.iter().any(|remote| remote == name) || name.ends_with("/HEAD") {
            (1, name)
        } else {
            (0, name)
        };
        if kind < priority || name.starts_with("HEAD -> ") {
            priority = kind;
            label = Some(text);
        }
        kinds[kind] = true;
    }
    label.map(|text| (text, kinds))
}

pub(super) fn decorations(
    commit: &Commit,
    status: &Status,
) -> Option<impl gpui_kit::IntoElement + use<>> {
    let (label, kinds) = summary(&commit.refs, status)?;
    let hint = commit.refs.replace(", ", "\n");
    let colors = [style::accent(), style::tone(177), style::tone(222)];
    let mut colors = colors
        .into_iter()
        .zip(kinds)
        .filter_map(|(color, present)| present.then_some(color));
    let first = colors.next()?;
    Some(
        h_flex()
            .id(SharedString::from(format!("refs-{}", commit.id)))
            .max_w(px(140.))
            .flex_none()
            .rounded_md()
            .px_1()
            .gap_1()
            .bg(first.opacity(0.16))
            .text_color(first)
            .text_xs()
            .child(div().min_w_0().truncate().child(label.to_owned()))
            .children(colors.map(|color| div().size(px(7.)).flex_none().rounded_full().bg(color)))
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
    )
}

impl Repository {
    pub(super) fn group_actions(&self, line: Div, tracked: bool, cx: &Context<'_, Self>) -> Div {
        let blocked = self.busy
            || self.status.revision.is_empty()
            || self.status.files.iter().any(|f| f.conflict);
        let mut line = line.child(div().flex_1());
        if tracked {
            let revision = self.status.revision.clone();
            line = line.child(
                style::icon_button(
                    cx,
                    "discard-all",
                    IconName::Undo2,
                    "Discard unstaged changes",
                )
                .disabled(blocked)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.confirm_discard(None, false, &revision, window, cx);
                })),
            );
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
            Some(("main", [true, true, true]))
        );
        assert_eq!(summary("", &status), None);
    }
}
