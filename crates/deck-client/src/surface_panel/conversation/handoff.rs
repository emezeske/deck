//! The owner reviews the agent's report here. A confirmation sends an
//! instruction to that session. No Git command runs on the viewing client.
use super::{Command, Conversation, Link, Reply, SurfaceId, h_flex, style, v_flex};
use anyhow::bail;
use deck_protocol::worktree::{Report, Request};
use gpui_kit::{
    Context, ParentElement as _, Styled as _, assets::IconName, component::Disableable as _, div,
};

pub(super) fn read(
    link: &mut Link,
    project: &str,
    surface: SurfaceId,
) -> anyhow::Result<Option<Box<Report>>> {
    let Reply::Report(report) = link.worktree(project, Request::Report { surface })? else {
        bail!("missing worktree report")
    };
    Ok(report)
}

impl Conversation {
    pub(super) fn handoff(report: &Report, busy: bool, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let details = report.clone();
        let project = report.project.clone();
        let id = report.id.clone();
        let files =
            style::icon_button(cx, "review-files", IconName::GitCompare, "Worktree changes")
                .on_click(cx.listener(move |chat, _, _, cx| {
                    if let Some(panel) = chat.panel.upgrade() {
                        let target =
                            crate::workspace::OpenTarget::worktree(panel.entity_id().into());
                        let command = Command::Open {
                            project: project.clone(),
                            kind: deck_protocol::SurfaceKind::Git { module: None },
                        };
                        let connection = panel.read(cx).connection.clone();
                        connection.update(cx, |connection, cx| {
                            connection.open(command, Some(target), cx);
                        });
                    }
                }));
        let integrate=style::outlined(cx, "integrate").label("Integrate…").disabled(busy)
            .on_click(cx.listener(move|_,_,window,cx|{
                let report=details.clone();
                let text=details.clone();
                let this=cx.weak_entity();
                style::choices(
                    "Ask this agent to integrate?",
                    vec!["Integrate locally","Integrate and push"],
                    move||v_flex().gap_2()
                      .child(div().child(text.summary.clone()))
                      .child(div().text_color(style::muted()).child("Verification reported by the agent"))
                      .child(div().child(text.verification.clone()))
                      .child(div().text_color(style::muted()).child("Squash into main. Keep this worktree. A changed revision requires a new approval.")),
                    window,cx,
                    move |choice,_,cx|{
                        let _closed=this.update(cx,|chat,cx|chat.authorize(report,choice==1,cx));
                    },
                );
            }));
        let dismiss = style::icon_button(cx, "hide-report", IconName::X, "Dismiss report")
            .on_click(cx.listener(move |chat, _, _, cx| {
                chat.dismissed_report = Some(id.clone());
                cx.notify();
            }));
        h_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(report.summary.clone()),
            )
            .child(files)
            .child(integrate)
            .child(dismiss)
    }

    fn authorize(&mut self, report: Report, push: bool, cx: &mut Context<'_, Self>) {
        let surface = self.surface;
        let peer = self.peer.clone();
        self.dismissed_report = Some(report.id.clone());
        cx.notify();
        cx.spawn(async move|this,cx|{
            let result=cx.background_executor().spawn(async move{
                let approval=Request::Approve{surface,id:report.id.clone()};
                let Reply::Done=peer.connect()?.worktree(&report.project,approval)? else{
                    bail!("missing approval receipt")
                };
                let publish=if push {"After verifying the result, push that main commit normally. Never force push."}else{"Do not push."};
                let text=format!("I approve local squash integration of report {} (task {} onto main {}). Run deck worktree integrate {} --message with an appropriate commit message. Stop if either revision changed or any check fails. {publish} Keep the worktree and report the outcome.",report.id,report.head,report.base,report.id);
                let Reply::Messages(messages)=Link::local()?.call(Command::Send{
                    session:None,to:format!("{}/{}",peer.key,surface.0),text
                })? else{bail!("missing integration request receipt")};
                anyhow::ensure!(!messages.is_empty(),"missing integration request receipt");
                Ok::<_,anyhow::Error>(())
            }).await;
            if let Err(error)=result{
                let _closed=this.update(cx,|chat,cx|{
                    chat.dismissed_report=None;
                    chat.error=format!("Check chat before retrying integration. {error:#}");
                    cx.notify();
                });
            }
        }).detach();
    }
}
