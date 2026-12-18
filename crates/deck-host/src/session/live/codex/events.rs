//! Translate only recognized app-server operations. Provider JSON stays
//! in the detached process and never becomes a command on a remote host.
use super::{CodexAction, Decision, Driver, Event, ItemKind, Value, Worker, json, required};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::live::Question;
use std::fmt::Write as _;

pub(super) struct Approval {
    id: Value,
    response: Response,
}

enum Response {
    Decision,
    Permissions(Value),
    Input { key: String, answers: Value },
}

pub(super) fn short(text: &str) -> String {
    if text.len() > 8192 {
        format!("{}…", &text[..text.floor_char_boundary(8189)])
    } else {
        text.into()
    }
}

pub(super) fn show(
    driver: &mut Driver,
    id: &str,
    kind: ItemKind,
    text: &str,
) -> anyhow::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let mut rest = text;
    let mut first = true;
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rest.floor_char_boundary(rest.len().min(8192)));
        driver.publish(if first {
            Event::CodexItem {
                id: id.into(),
                kind,
                text: chunk.into(),
            }
        } else {
            Event::Text {
                item: id.into(),
                delta: chunk.into(),
            }
        })?;
        first = false;
        rest = tail;
    }
    Ok(())
}

fn string<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}

fn notice(driver: &mut Driver, text: &str) -> anyhow::Result<()> {
    show(
        driver,
        &uuid::Uuid::new_v4().to_string(),
        ItemKind::Notice,
        &short(text),
    )
}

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
        "userMessage" => (
            ItemKind::User,
            item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|part| part["text"].as_str().unwrap_or("[Attachment]"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        "agentMessage" | "plan" => (ItemKind::Assistant, field("text").to_owned()),
        "enteredReviewMode" | "exitedReviewMode" => (ItemKind::Review, field("review").to_owned()),
        "commandExecution" => (
            ItemKind::Tool,
            format!(
                "{}\n{}\n{}",
                field("command"),
                field("status"),
                field("aggregatedOutput")
            ),
        ),
        "fileChange" => (
            ItemKind::Tool,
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
        "reasoning" => (
            ItemKind::Tool,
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
    if matches!(kind, ItemKind::Tool | ItemKind::Subagent) {
        show(driver, id, kind, &short(&text))
    } else {
        show(driver, id, kind, &text)
    }
}

pub(super) fn response(
    driver: &mut Driver,
    value: &Value,
    command: CodexAction,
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
        if let CodexAction::Send { text, .. } | CodexAction::Steer(text) = command {
            show(
                driver,
                &format!("deck-{id}"),
                ItemKind::Notice,
                &format!("Unsent message\n\n{text}"),
            )?;
        }
    } else if matches!(
        command,
        CodexAction::Send { .. } | CodexAction::Review | CodexAction::Inbox(_)
    ) {
        // Notifications and replies can cross. A fast turn can already
        // have finished when its start acknowledgement reaches us.
        let turn = required(&result["turn"], "id")?;
        if let CodexAction::Inbox(digest) = command {
            ack = Some(digest);
        }
        if Some(turn) != completed {
            started = Some(turn.to_owned());
        }
    } else if command == CodexAction::Skills {
        let mut skills = Vec::new();
        for group in result["data"].as_array().into_iter().flatten() {
            for skill in group["skills"].as_array().into_iter().flatten() {
                if skill["enabled"] != false {
                    skills.push(format!(
                        "- `$`**{}** {}",
                        string(skill, "name"),
                        string(skill, "description")
                    ));
                }
            }
        }
        notice(
            driver,
            &if skills.is_empty() {
                "No enabled skills".into()
            } else {
                format!(
                    "Use `$name` in a message to invoke a skill.\n\n{}",
                    skills.join("\n")
                )
            },
        )?;
    }
    driver.update_codex(|state| {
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
                ensure!(
                    !questions.is_empty() && questions.len() <= 16,
                    "unsupported question count"
                );
                let mut keys = std::collections::BTreeSet::new();
                let mut requests = Vec::new();
                for question in questions {
                    let key = required(question, "id")?;
                    ensure!(
                        keys.insert(key) && question["isSecret"] != true,
                        "unsupported question"
                    );
                    let mut prompt = string(question, "question").to_owned();
                    for option in question["options"].as_array().into_iter().flatten() {
                        write!(
                            prompt,
                            "\n{}  {}",
                            string(option, "label"),
                            string(option, "description")
                        )?;
                    }
                    requests.push((key, Question::CodexInput { prompt }));
                }
                for (key, question) in requests {
                    match driver.ask(question) {
                        Ok(ticket) => {
                            self.pending.insert(
                                ticket,
                                Approval {
                                    id: id.clone(),
                                    response: Response::Input {
                                        key: key.into(),
                                        answers: json!({}),
                                    },
                                },
                            );
                        }
                        Err(error) => {
                            self.pending.retain(|ticket, entry| {
                                if entry.id == *id {
                                    driver.cancel(*ticket);
                                    false
                                } else {
                                    true
                                }
                            });
                            return Err(error);
                        }
                    }
                }
                return Ok(());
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
            Response::Input { key, mut answers } => {
                let Decision::CodexReply(text) = decision else {
                    bail!("expected input")
                };
                answers[key] = json!({"answers":[text]});
                if let Some(next) = self.pending.values_mut().find(|next| next.id == request.id) {
                    let Response::Input { answers: carry, .. } = &mut next.response else {
                        bail!("mixed Codex response types")
                    };
                    if let (Some(carry), Value::Object(values)) = (carry.as_object_mut(), answers) {
                        carry.extend(values);
                    }
                    return Ok(());
                }
                json!({"answers":answers})
            }
        };
        self.send(json!({"id":request.id,"result":result}))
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
            return Ok(());
        }
        match method {
            "turn/started" => {
                let id = required(&p["turn"], "id")?;
                // Inline review announces a nested turn. Its items and
                // completion belong to the ID returned by review/start.
                driver.update_codex(|state| {
                    if state.turn.is_none() && self.completed.as_deref() != Some(id) {
                        state.turn = Some(id.into());
                    }
                })?;
            }
            "turn/completed" => {
                let turn = &p["turn"];
                let id = required(turn, "id")?;
                let mut current = false;
                driver.update_codex(|state| {
                    if state.turn.as_deref().is_none_or(|active| active == id) {
                        state.turn = None;
                        current = true;
                    }
                })?;
                if !current {
                    return Ok(());
                }
                self.completed = Some(id.into());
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
                let tokens = p["tokenUsage"]["total"]["totalTokens"].as_u64();
                driver.update_codex(|state| state.tokens = tokens)?;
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
            "item/started" | "item/completed" => item(driver, &p["item"])?,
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
