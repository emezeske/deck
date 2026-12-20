//! Chat and patches are literal selectable text. Neither a collaborator
//! nor a file should be able to embed an active link or image here.
use super::{Message, continuation, invocation, prose};
use crate::{grid_view, style};
use deck_protocol::control::ChatLine;
use gpui_kit::{
    HighlightStyle, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _,
    base::SelectableText, div, prelude::FluentBuilder as _, px,
};
use std::ops::Range;

pub(super) struct Detail {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    code: bool,
}

#[derive(Default)]
struct Content {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
}

impl Content {
    fn line(&mut self, text: &str, color: Option<Hsla>, tint: bool) {
        let start = self.text.len();
        self.text.push_str(text);
        if let Some(color) = color
            && start < self.text.len()
        {
            self.highlights.push((
                start..self.text.len(),
                HighlightStyle {
                    color: Some(color),
                    background_color: tint.then(|| color.opacity(0.12)),
                    ..Default::default()
                },
            ));
        }
        self.text.push('\n');
    }

    fn patch(&mut self, text: &str) {
        let mut lines = text.lines();
        if let Some(completed) = text.strip_prefix("completed\n") {
            lines = completed.lines();
            if let Some(path) = lines.next() {
                self.line(path, Some(style::accent()), false);
            }
        }
        for line in lines {
            if matches!(line, "*** Begin Patch" | "*** End Patch") {
                continue;
            }
            let header = line.starts_with("@@")
                || line.starts_with("*** ")
                || line.starts_with("diff --git ");
            let color = if header {
                Some(style::accent())
            } else if line.starts_with('+') {
                Some(style::tone(10))
            } else if line.starts_with('-') {
                Some(style::error())
            } else {
                None
            };
            self.line(line, color, !header);
        }
    }

    fn edit(&mut self, name: &str, input: &str) -> bool {
        if matches!(name, "apply_patch" | "functions.apply_patch")
            && input.starts_with("*** Begin Patch")
        {
            self.patch(input);
            return true;
        }
        if !matches!(name, "Edit" | "Write" | "NotebookEdit") {
            return false;
        }
        let Ok(data) = serde_json::from_str::<serde_json::Value>(input) else {
            return false;
        };
        let Some(path) = data["file_path"]
            .as_str()
            .or_else(|| data["notebook_path"].as_str())
        else {
            return false;
        };
        if let (Some(old), Some(new)) = (data["old_string"].as_str(), data["new_string"].as_str()) {
            self.line(path, Some(style::accent()), false);
            self.replace(old, new);
        } else if let Some(text) = data["content"]
            .as_str()
            .or_else(|| data["new_source"].as_str())
        {
            self.line(path, Some(style::accent()), false);
            self.line(
                "File contents · previous version unavailable",
                Some(style::muted()),
                false,
            );
            self.line(text, None, false);
        } else {
            return false;
        }
        true
    }

    // Claude records the replaced span, not a file snapshot. Keep one
    // context line on either side without guessing historical line numbers.
    fn replace(&mut self, old: &str, new: &str) {
        let mut before = old.split_inclusive('\n').peekable();
        let mut after = new.split_inclusive('\n').peekable();
        let mut context = None;
        while before.peek().is_some() && before.peek() == after.peek() {
            context = before.next();
            after.next();
        }
        if let Some(line) = context {
            self.line(&format!(" {}", line.trim_end_matches('\n')), None, false);
        }
        let mut before: Vec<_> = before.collect();
        let mut after: Vec<_> = after.collect();
        let mut tail = None;
        while !before.is_empty() && before.last() == after.last() {
            tail = before.pop();
            after.pop();
        }
        for (lines, prefix, color) in [(before, '-', style::error()), (after, '+', style::tone(10))]
        {
            for line in lines {
                self.line(
                    &format!("{prefix}{}", line.trim_end_matches('\n')),
                    Some(color),
                    true,
                );
            }
        }
        if let Some(line) = tail {
            self.line(&format!(" {}", line.trim_end_matches('\n')), None, false);
        }
    }

    fn finish(mut self, code: bool) -> Detail {
        self.text.pop();
        Detail {
            text: self.text.into(),
            highlights: self.highlights,
            code,
        }
    }
}

impl Detail {
    pub(super) fn chat(lines: &[ChatLine]) -> Self {
        let mut content = Content::default();
        for line in lines {
            if !content.text.is_empty() {
                content.text.push('\n');
            }
            content.line(
                &format!("{} → {}", line.from, line.to),
                Some(style::muted()),
                false,
            );
            content.line(&line.text, None, false);
        }
        content.finish(false)
    }

    pub(super) fn changes(rows: &[Message]) -> Option<Self> {
        if !rows.iter().any(|row| {
            row.role == "File changes"
                || row.role == "Tool"
                    && matches!(
                        row.text.split_once(' '),
                        Some((
                            "Edit"
                                | "NotebookEdit"
                                | "Write"
                                | "apply_patch"
                                | "functions.apply_patch",
                            _
                        ))
                    )
        }) {
            return None;
        }
        let mut content = Content::default();
        let mut changed = false;
        for group in rows.chunk_by(continuation) {
            let text = prose(group);
            if !content.text.is_empty() {
                content.text.push('\n');
            }
            if group[0].role == "File changes" {
                content.patch(&text);
                changed = true;
            } else if group[0].role == "Tool"
                && let Some((name, input)) = invocation(&text)
                && content.edit(name, input)
            {
                changed = true;
            } else {
                content.line(&text, None, false);
            }
        }
        changed.then(|| content.finish(true))
    }

    pub(super) fn render(&self, index: usize) -> impl IntoElement + use<> {
        div()
            .ml_2()
            .pl_3()
            .border_l_1()
            .border_color(style::border())
            .min_w_0()
            .when(self.code, |view| {
                view.font_family(grid_view::font_family())
                    .text_size(px(13.))
            })
            .child(
                SelectableText::new(("detail", index), self.text.clone())
                    .highlights(self.highlights.iter().cloned()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_and_claude_edits_show_the_same_colored_lines() {
        for (role, text) in [
            (
                "File changes",
                "completed\npath.rs\n@@ -1 +1 @@\n-old\n+new",
            ),
            (
                "Tool",
                "apply_patch *** Begin Patch\n*** Update File: path.rs\n@@\n-old\n+new\n*** End Patch",
            ),
            (
                "Tool",
                r#"Edit {"file_path":"path.rs","old_string":"old","new_string":"new"}"#,
            ),
        ] {
            let view = Detail::changes(&[Message {
                id: 1,
                role: role.into(),
                text: text.into(),
            }])
            .unwrap();
            for (line, color) in [("-old", style::error()), ("+new", style::tone(10))] {
                assert!(
                    view.highlights
                        .iter()
                        .any(|(range, mark)| &view.text[range.clone()] == line
                            && mark.color == Some(color))
                );
            }
            assert!(!view.text.contains("completed"));
        }
    }
    #[test]
    fn a_write_without_a_baseline_does_not_claim_every_line_is_an_addition() {
        let view = Detail::changes(&[Message {
            id: 1,
            role: "Tool".into(),
            text: r#"Write {"file_path":"src/a","content":"body"}"#.into(),
        }])
        .unwrap();
        assert!(view.text.contains("previous version unavailable"));
        assert!(view.text.ends_with("body"));
    }
}
