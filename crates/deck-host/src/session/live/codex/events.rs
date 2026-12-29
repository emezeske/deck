//! Translate only recognized app-server operations. Provider JSON stays
//! in the detached process and never becomes a command on a remote host.
use super::super::status::{Kind, Seen};
use super::{AgentAction, Decision, Driver, Event, ItemKind, Value, Worker, json, required};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::live::{Ask, Choice, MAX_CHOICES, MAX_QUESTIONS, Phase, Question};
use std::fmt::Write as _;

pub(super) struct Approval {
    id: Value,
    response: Response,
}

enum Response {
    Decision,
    Permissions(Value),
    /// The question IDs, in the order the answers come back.
    Input(Vec<String>),
}

use super::{notice, short, show, string};

pub(super) fn item(driver: &mut Driver, item: &Value) -> anyhow::Result<()> {
    let Some(id) = item["id"].as_str() else {
        return Ok(());
    };
    let id = if item["type"] == "userMessage" {
        item["clientId"]
            .as_str()
            .filter(|key| key.starts_with("deck-"))
            .unwrap_or(id)
    } else {
        id
    };
    let field = |key| string(item, key);
    let (kind, text) = match field("type") {
        "userMessage" => {
            let mut parts = Vec::new();
            for (index, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                if let Some(text) = part["text"].as_str() {
                    parts.push(text);
                } else if part["type"] == "image" {
                    let hash = string(part, "url")
                        .strip_prefix("data:image/png;base64,")
                        .and_then(super::super::images::image_hash);
                    show(
                        driver,
                        &format!("picture-{index}-{id}"),
                        ItemKind::Image,
                        hash.as_deref().unwrap_or("image"),
                    )?;
                } else {
                    parts.push("[Attachment]");
                }
            }
            (ItemKind::User, parts.join("\n"))
        }
        "agentMessage" | "plan" => (ItemKind::Assistant, field("text").to_owned()),
        // Codex reports a path on the session machine, not an attachment.
        // Keep the same tool representation used in saved rollouts.
        "imageView" => (
            ItemKind::Tool,
            format!("view_image {}", json!({"path": field("path")})),
        ),
        "enteredReviewMode" | "exitedReviewMode" => (ItemKind::Review, field("review").to_owned()),
        "commandExecution" => (
            ItemKind::Command,
            format!(
                "{}\n{}\n{}",
                field("command"),
                field("status"),
                field("aggregatedOutput")
            ),
        ),
        "fileChange" => (
            ItemKind::Changes,
            format!(
                "{}\n{}",
                field("status"),
                item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|change| format!("{}\n{}", string(change, "path"), string(change, "diff")))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        ),
        "collabAgentToolCall" => (
            ItemKind::Subagent,
            format!(
                "{} {}\n{}\n{}",
                field("tool"),
                field("status"),
                field("prompt"),
                item["agentsStates"]
            ),
        ),
        "subAgentActivity" => (
            ItemKind::Subagent,
            format!("{} {}", field("agentPath"), field("kind")),
        ),
        "mcpToolCall" | "dynamicToolCall" => (
            ItemKind::Tool,
            format!("{} {} {}", field("server"), field("tool"), field("status")),
        ),
        "webSearch" => (ItemKind::Tool, format!("Search {}", field("query"))),
        "functionCallOutput" => {
            let output = &item["output"];
            let text = output
                .as_str()
                .map_or_else(|| output.to_string(), str::to_owned);
            (ItemKind::Output, text)
        }
        "sleep" => return Ok(()),
        "reasoning" => (
            ItemKind::Reasoning,
            item["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        "contextCompaction" => (ItemKind::Notice, "Context compacted".into()),
        other => return driver.publish(Event::Unsupported(other.into())),
    };
    if matches!(
        kind,
        ItemKind::Tool
            | ItemKind::Subagent
            | ItemKind::Command
            | ItemKind::Changes
            | ItemKind::Output
            | ItemKind::Reasoning
    ) {
        show(driver, id, kind, &short(&text))
    } else {
        show(driver, id, kind, &text)
    }
}

pub(super) fn response(
    driver: &mut Driver,
    value: &Value,
    command: &AgentAction,
    id: u64,
    completed: Option<&str>,
) -> anyhow::Result<()> {
    let result = &value["result"];
    let mut started = None;
    let mut ack = None;
    if let Some(error) = value.get("error") {
        notice(
            driver,
            &format!("Codex refused the request. {}", string(error, "message")),
        )?;
        if let AgentAction::Send { text, .. } | AgentAction::Steer(text) = command {
            show(
                driver,
                &format!("deck-{id}"),
                ItemKind::Notice,
                &format!("Unsent message\n\n{text}"),
            )?;
        }
    } else if matches!(command, AgentAction::Send { .. } | AgentAction::Inbox(..)) {
        // Notifications and replies can cross. A fast turn can already
        // have finished when its start acknowledgement reaches us.
        let turn = required(&result["turn"], "id")?;
        if let AgentAction::Inbox(digest, _) = command {
            ack = Some(*digest);
        }
        if Some(turn) != completed {
            started = Some(turn.to_owned());
        }
    }
    driver.finish_submission(value.get("error").is_none())?;
    driver.update_agent(|state| {
        if value.get("error").is_none()
            && let Some(choice) = command.selection()
        {
            state.selected.clone_from(choice);
        }
        state.submitting = false;
        if ack.is_some() {
            state.inbox_ack = ack;
        }
        if started.is_some() {
            state.turn = started;
        }
    })
}

impl Worker {
    fn ask(
        &mut self,
        driver: &mut Driver,
        id: &Value,
        method: &str,
        p: &Value,
    ) -> anyhow::Result<()> {
        ensure!(
            id.is_number() || id.as_str().is_some_and(|s| s.len() <= 256),
            "invalid request ID"
        );
        ensure!(
            !self.pending.values().any(|entry| entry.id == *id),
            "duplicate request ID"
        );
        let (question, response) = match method {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                let action = if method.contains("fileChange") {
                    "Allow file changes"
                } else {
                    "Run command"
                };
                let mut command = action.to_owned();
                for key in [
                    "command",
                    "cwd",
                    "reason",
                    "grantRoot",
                    "additionalPermissions",
                    "networkApprovalContext",
                ] {
                    if !p[key].is_null() {
                        let detail = p[key]
                            .as_str()
                            .map_or_else(|| p[key].to_string(), str::to_owned);
                        write!(command, "\n{key}  {detail}")?;
                    }
                }
                (Question::CodexCommand { command }, Response::Decision)
            }
            "item/permissions/requestApproval" => {
                let permissions = &p["permissions"];
                ensure!(permissions.is_object(), "invalid permissions");
                (
                    Question::CodexCommand {
                        command: format!(
                            "Allow for this turn?\n{}\n{permissions}",
                            string(p, "reason")
                        ),
                    },
                    Response::Permissions(permissions.clone()),
                )
            }
            "item/tool/requestUserInput" => {
                let questions = p["questions"].as_array().context("missing questions")?;
                // Before the loop: its duplicate check is quadratic.
                ensure!(questions.len() <= MAX_QUESTIONS, "too many questions");
                let mut keys = Vec::new();
                let mut asks = Vec::new();
                for question in questions {
                    let key = required(question, "id")?;
                    ensure!(
                        !keys.contains(&key) && question["isSecret"] != true,
                        "unsupported question"
                    );
                    keys.push(key);
                    let options = question["options"]
                        .as_array()
                        .map_or(&[][..], Vec::as_slice);
                    ensure!(options.len() <= MAX_CHOICES, "too many options");
                    asks.push(Ask {
                        header: string(question, "header").into(),
                        question: string(question, "question").into(),
                        options: options
                            .iter()
                            .map(|option| Choice {
                                label: string(option, "label").into(),
                                description: string(option, "description").into(),
                            })
                            .collect(),
                        multiple: false,
                    });
                }
                (
                    Question::Questions(asks),
                    Response::Input(keys.into_iter().map(str::to_owned).collect()),
                )
            }
            _ => bail!("unsupported Codex request"),
        };
        let ticket = driver.ask(question)?;
        self.pending.insert(
            ticket,
            Approval {
                id: id.clone(),
                response,
            },
        );
        Ok(())
    }

    pub(super) fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()> {
        let Some(request) = self.pending.remove(&ticket) else {
            return Ok(());
        };
        let accept = decision == Decision::CodexAccept;
        let result = match request.response {
            Response::Decision => json!({"decision":if accept{"accept"}else{"decline"}}),
            Response::Permissions(profile) => {
                json!({"permissions":if accept{profile}else{json!({})},"scope":"turn"})
            }
            Response::Input(keys) => {
                let answers = match decision {
                    Decision::Answers(answers) => answers,
                    // Codex has no decline for questions: an error reply
                    // fails the tool call, which the model reads as "not
                    // answered" rather than as an empty answer.
                    Decision::CodexDecline => {
                        return self.send(json!({"id":request.id,"error":{"code":-32000,"message":"The user declined to answer in Deck"}}));
                    }
                    _ => bail!("expected answers"),
                };
                let keyed: serde_json::Map<_, _> = keys
                    .into_iter()
                    .zip(answers)
                    .map(|(key, answer)| (key, json!({"answers": answer})))
                    .collect();
                json!({"answers":keyed})
            }
        };
        self.send(json!({"id":request.id,"result":result}))
    }

    /// Sub-agents run as their own threads. The parent sees them through
    /// activity items, which name their task, and through its collaboration
    /// calls, which report each target's last known state. Neither reports
    /// one that failed: see `subagent_status`.
    pub(super) fn track(
        &mut self,
        driver: &mut Driver,
        item: &Value,
        seen: Seen,
    ) -> anyhow::Result<()> {
        match string(item, "type") {
            "subAgentActivity" => {
                let thread = string(item, "agentThreadId");
                match string(item, "kind") {
                    "started" | "interacted" => {
                        // `/root/cutover_review` names the task `cutover review`.
                        let task = string(item, "agentPath")
                            .rsplit('/')
                            .find(|segment| !segment.is_empty())
                            .unwrap_or_default()
                            .replace('_', " ");
                        // A message can reach one that finished without giving
                        // it a turn. If it does get one, its status says so.
                        let message = string(item, "kind") == "interacted";
                        if message && self.status.knows(thread) {
                            return Ok(());
                        }
                        self.status.start(Kind::Subagent, thread, None, &task, seen);
                        if message {
                            self.status.finish(Kind::Subagent, thread, seen);
                        }
                    }
                    "completed" | "interrupted" => {
                        self.status.finish(Kind::Subagent, thread, seen);
                    }
                    _ => return Ok(()),
                }
            }
            "collabAgentToolCall" => {
                let Some(states) = item["agentsStates"].as_object() else {
                    return Ok(());
                };
                for (thread, state) in states {
                    match string(state, "status") {
                        "pendingInit" | "running" => {
                            self.status.start(Kind::Subagent, thread, None, "", seen);
                        }
                        "completed" | "errored" | "shutdown" | "interrupted" | "notFound" => {
                            self.status.finish(Kind::Subagent, thread, seen);
                        }
                        _ => {}
                    }
                }
            }
            _ => return Ok(()),
        }
        self.status.publish(driver)
    }

    /// Codex reports every loaded thread's status. For a sub-agent whose turn
    /// failed, for example one stopped by a safety filter, this is the only
    /// sign of its end that names it.
    fn subagent_status(&mut self, driver: &mut Driver, p: &Value) -> anyhow::Result<()> {
        let thread = string(p, "threadId");
        if !self.status.knows(thread) {
            return Ok(());
        }
        match string(&p["status"], "type") {
            "active" => self
                .status
                .start(Kind::Subagent, thread, None, "", Seen::Live),
            "idle" | "systemError" | "notLoaded" => {
                self.status.finish(Kind::Subagent, thread, Seen::Live);
            }
            _ => return Ok(()),
        }
        self.status.publish(driver)
    }

    pub(super) fn notification(
        &mut self,
        driver: &mut Driver,
        method: &str,
        id: Option<&Value>,
        p: &Value,
    ) -> anyhow::Result<()> {
        if let Some(id) = id {
            if p["threadId"] != self.thread || self.ask(driver, id, method, p).is_err() {
                self.reject(id)?;
                driver.publish(Event::Unsupported(method.into()))?;
            }
            return Ok(());
        }
        if p["threadId"] != self.thread {
            if method == "thread/status/changed" {
                self.subagent_status(driver, p)?;
            }
            return Ok(());
        }
        match method {
            "thread/name/updated" => {
                if let Some(name) = p["threadName"].as_str() {
                    self.thread_name(name);
                }
            }
            "turn/started" => {
                let id = required(&p["turn"], "id")?;
                // Inline review announces a nested turn. Its items and
                // completion belong to the original turn.
                driver.update_agent(|state| {
                    if state.turn.is_none() && self.completed.as_deref() != Some(id) {
                        state.turn = Some(id.into());
                    }
                })?;
            }
            "turn/completed" => {
                let turn = &p["turn"];
                let id = required(turn, "id")?;
                let mut current = false;
                driver.update_agent(|state| {
                    if state.turn.as_deref().is_none_or(|active| active == id) {
                        state.turn = None;
                        current = true;
                    }
                })?;
                if !current {
                    return Ok(());
                }
                self.completed = Some(id.into());
                // Codex keeps a yielded command's item open until its process
                // exits, which can be long after the turn that started it.
                let left = std::mem::take(&mut self.commands);
                if !left.is_empty() {
                    for (id, command) in left {
                        self.status
                            .start(Kind::Command, &id, None, &command, Seen::Live);
                    }
                    self.status.publish(driver)?;
                }
                for ticket in self.pending.keys() {
                    driver.cancel(*ticket);
                }
                self.pending.clear();
                if turn["status"] == "failed" {
                    notice(
                        driver,
                        &format!("Turn failed. {}", string(&turn["error"], "message")),
                    )?;
                }
                if turn["status"] == "interrupted" {
                    notice(driver, "Stopped")?;
                }
            }
            "serverRequest/resolved" => {
                self.pending.retain(|ticket, entry| {
                    if entry.id == p["requestId"] {
                        driver.cancel(*ticket);
                        false
                    } else {
                        true
                    }
                });
            }
            "thread/tokenUsage/updated" => {
                let usage = &p["tokenUsage"];
                let tokens = usage["total"]["totalTokens"].as_u64();
                driver.update_agent(|state| state.tokens = tokens)?;
                // The total is cumulative across the thread. What the model
                // saw last is what fills its window.
                if let (Some(used), Some(window)) = (
                    usage["last"]["totalTokens"].as_u64(),
                    usage["modelContextWindow"].as_u64(),
                ) {
                    self.status.context(used, window);
                    self.status.publish(driver)?;
                }
            }
            "item/agentMessage/delta" | "item/plan/delta" => {
                let mut rest = string(p, "delta");
                while !rest.is_empty() {
                    let (delta, tail) =
                        rest.split_at(rest.floor_char_boundary(rest.len().min(8192)));
                    driver.publish(Event::Text {
                        item: required(p, "itemId")?.into(),
                        delta: delta.into(),
                    })?;
                    rest = tail;
                }
            }
            "item/started" | "item/completed" => {
                let value = &p["item"];
                let id = string(value, "id");
                if driver.current_turn(string(p, "turnId")) {
                    if method == "item/started" {
                        let phase = match string(value, "type") {
                            "reasoning" => Some(Phase::Thinking),
                            "agentMessage" | "plan" => Some(Phase::Writing),
                            "commandExecution" => Some(Phase::Command),
                            "imageView" => Some(Phase::Reading),
                            "fileChange" => Some(Phase::Editing),
                            "webSearch" => Some(Phase::Searching),
                            "mcpToolCall" | "dynamicToolCall" => Some(Phase::Tool),
                            "contextCompaction" => Some(Phase::Compacting),
                            "sleep" => Some(Phase::Waiting),
                            "collabAgentToolCall" => Some(match string(value, "tool") {
                                "wait" => Phase::WaitingForAgent,
                                _ => Phase::Agent,
                            }),
                            _ => None,
                        };
                        if let Some(phase) = phase {
                            driver.start_tool(id, phase);
                        }
                    } else {
                        driver.finish_tool(id);
                    }
                }
                item(driver, value)?;
                self.track(driver, value, Seen::Live)?;
                if value["type"] == "commandExecution" {
                    if method == "item/started" {
                        self.commands
                            .insert(id.into(), short(string(value, "command")));
                    } else if self.commands.remove(id).is_none()
                        && self.status.finish(Kind::Command, id, Seen::Live)
                    {
                        self.status.publish(driver)?;
                    }
                }
            }
            "turn/plan/updated" => {
                let plan = p["plan"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|step| format!("- {}  {}", string(step, "status"), string(step, "step")))
                    .collect::<Vec<_>>()
                    .join("\n");
                driver.publish(Event::CodexPlan {
                    turn: required(p, "turnId")?.into(),
                    plan: short(&plan),
                })?;
            }
            "turn/diff/updated" => show(
                driver,
                &format!("diff-{}", string(p, "turnId")),
                ItemKind::Tool,
                &short(string(p, "diff")),
            )?,
            "error" => notice(driver, string(&p["error"], "message"))?,
            _ => {}
        }
        Ok(())
    }
}
