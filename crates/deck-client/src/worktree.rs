//! The same creation dialog serves Home, project windows and agent forks.
use crate::{style, workspace::Target};
use anyhow::{Context as _, bail};
use deck_protocol::{
    SurfaceId, SurfaceKind,
    control::{Checkout, Command, Reply},
};
use gpui_kit::StatefulInteractiveElement as _;
use gpui_kit::component::{
    WindowExt as _, h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::{App, AppContext as _, ParentElement as _, Styled as _, Window, div, px};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, PartialEq)]
enum Start {
    Empty,
    Claude,
    Codex,
    Fork(SurfaceId),
}

fn launch(
    target: &Target,
    source: &str,
    name: String,
    start: Start,
) -> anyhow::Result<(Checkout, Option<SurfaceId>)> {
    let mut link = target.connect()?;
    let checkout = link.create_worktree(source, name)?;
    let project = checkout.project.id.clone();
    let command = match start {
        Start::Empty => return Ok((checkout, None)),
        Start::Fork(surface) => {
            Command::Archive(deck_protocol::archive::Request::ForkInto { surface, project })
        }
        Start::Claude | Start::Codex => Command::Open {
            project,
            kind: if start == Start::Claude {
                SurfaceKind::Claude
            } else {
                SurfaceKind::Codex
            },
        },
    };
    let Reply::Opened(id) = link.call(command).with_context(|| {
        format!(
            "Created {}. Agent launch failed",
            deck_protocol::paths::project_label(&checkout.project.name)
        )
    })?
    else {
        bail!("expected an agent tab")
    };
    Ok((checkout, Some(id)))
}

pub(crate) fn prompt(
    target: Target,
    source: String,
    fork: Option<SurfaceId>,
    window: &mut Window,
    cx: &mut App,
) {
    let field = cx.new(|cx| InputState::new(window, cx).placeholder("Worktree name"));
    let input = field.clone();
    let selected = Rc::new(Cell::new(fork.map_or(Start::Empty, Start::Fork)));
    let choice = selected.clone();
    let pending = Rc::new(Cell::new(false));
    let creating = pending.clone();
    let footer = pending.clone();
    let submit = Rc::new(move |window: &mut Window, cx: &mut App| {
        let name = input.read(cx).value().trim().to_owned();
        if !deck_protocol::worktree::valid_task_name(&name) {
            style::alert("Choose a worktree name","Use letters, digits, underscores, hyphens or periods. Start with a letter, digit or underscore. The name main is reserved.".into(),window,cx);
            return;
        }
        let target = target.clone();
        let source = source.clone();
        let start = choice.get();
        if creating.replace(true) {
            return;
        }
        window.refresh();
        let handle = window.window_handle();
        // Escape or closing the window can dismiss the dialog while cloning.
        // Do not close another dialog when this job returns.
        let active = Rc::downgrade(&creating);
        cx.spawn(async move |cx| {
            let owner = target.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { launch(&owner, &source, name, start) })
                .await;
            cx.update(|cx| {
                if active.upgrade().is_some() {
                    let _closed = handle.update(cx, |_, window, cx| window.close_dialog(cx));
                }
                match outcome {
                    Ok((checkout, id)) => crate::open_scoped(target, id, Some(checkout), cx),
                    Err(error) => crate::show_error("Worktree setup failed", &error, cx),
                }
            });
        })
        .detach();
    });
    // The input handles Enter as an action before the dialog sees a raw key.
    // The listener must not keep submit (and therefore its own field) alive.
    let keyboard = Rc::downgrade(&submit);
    window
        .subscribe(&field, cx, move |_, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && let Some(submit) = keyboard.upgrade()
            {
                submit(window, cx);
            }
        })
        .detach();
    let focus = field.clone();
    style::dialog(
        if fork.is_some() {
            "Fork into new worktree"
        } else {
            "New worktree"
        },
        move || {
            if pending.get() {
                return v_flex().child("Creating worktree and checking out submodules…");
            }
            let mut body = v_flex()
                .gap_3()
                .child(
                    div()
                        .text_color(style::muted())
                        .child("Starts at the last commit. Local edits stay here. Only create worktrees you trust. Deck can run their commands automatically."),
                )
                .child(Input::new(&field));
            if fork.is_none() {
                let mut row = h_flex().gap_2();
                for (start, label) in [
                    (Start::Empty, "Empty"),
                    (Start::Codex, "Codex"),
                    (Start::Claude, "Claude"),
                ] {
                    let selected = selected.clone();
                    row = row.child(style::tab(label, selected.get() == start).on_click(
                        move |_, window, _| {
                            selected.set(start);
                            window.refresh();
                        },
                    ));
                }
                body = body.child(row);
            }
            body
        },
        px(0.),
        window,
        cx,
        move |cx| {
            if footer.get() {
                return h_flex().justify_end().child(
                    style::quiet("hide")
                        .label("Hide")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                );
            }
            let submit = submit.clone();
            h_flex()
                .justify_end()
                .gap_2()
                .child(
                    style::quiet("cancel")
                        .label("Cancel")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    style::primary("create", cx)
                        .label("Create")
                        .on_click(move |_, window, cx| submit(window, cx)),
                )
        },
    );
    window.on_next_frame(move |window, cx| focus.update(cx, |field, cx| field.focus(window, cx)));
}
