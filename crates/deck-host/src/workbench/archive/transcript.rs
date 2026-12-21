//! Decode only the conversation, never system instructions or hidden
//! reasoning. The unmodified JSONL stays separately in the local archive.
use serde_json::Value;

#[derive(Default)]
pub(crate) struct Batch {
    pub directory: Option<String>,
    pub title: Option<String>,
    pub first: Option<String>,
    pub parent: Option<String>,
    pub messages: Vec<(&'static str, String)>,
    /// Keep Claude sidechain records. A main transcript's sidechains are a
    /// sub-agent's turns, but a sub-agent's own transcript is all sidechain.
    pub sidechain: bool,
}

pub(crate) fn short(text: &str) -> String {
    text.split_whitespace()
        .take(32)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

/// Names a Codex sub-agent from its rollout header. A sub-agent has no user
/// prompt to title it: its task arrives as an encrypted message from the
/// parent thread, so without this every one is listed as just "codex".
fn subagent_title(header: &Value) -> Option<String> {
    let subagent = &header["source"]["subagent"];
    if !subagent.is_object() && !subagent.is_string() && header["thread_source"] != "subagent" {
        return None;
    }
    let spawn = &subagent["thread_spawn"];
    let field = |name: &str| {
        spawn[name]
            .as_str()
            .or_else(|| header[name].as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    // `agent_path` is the task's place in the parent's tree, such as
    // `/root/cutover_review`; the last segment names the task. Other kinds
    // of sub-agent carry only their kind, as a string.
    let task = field("agent_path")
        .and_then(|path| path.rsplit('/').find(|segment| !segment.is_empty()))
        .or_else(|| subagent.as_str())
        .map(|task| task.replace('_', " "));
    let title = match (task, field("agent_nickname")) {
        (Some(task), Some(nickname)) => format!("Sub-agent {task} ({nickname})"),
        (Some(task), None) => format!("Sub-agent {task}"),
        (None, Some(nickname)) => format!("Sub-agent {nickname}"),
        (None, None) => "Sub-agent".to_owned(),
    };
    Some(short(&title))
}

impl Batch {
    pub(crate) fn record(&mut self, agent: &str, id: &str, bytes: &[u8]) {
        let Ok(record) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        let kind = record["type"].as_str().unwrap_or_default();
        if agent == "codex" {
            let payload = &record["payload"];
            // Imported rollouts can start with another OS's path. A local
            // turn can supply the checkout without moving an existing one.
            let header = kind == "session_meta" && payload["id"] == id;
            if (header || kind == "turn_context") && self.directory.is_none() {
                self.directory = payload["cwd"]
                    .as_str()
                    .filter(|cwd| std::path::Path::new(cwd).is_absolute())
                    .map(str::to_owned);
            }
            if header {
                self.parent = payload["forked_from_id"]
                    .as_str()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok())
                    .map(|id| format!("codex:{id}"));
                self.title = subagent_title(payload);
            } else if kind == "response_item" {
                match payload["type"].as_str() {
                    Some("message") => self.message(payload),
                    Some("function_call" | "custom_tool_call") => {
                        let input = payload["arguments"]
                            .as_str()
                            .or_else(|| payload["input"].as_str())
                            .unwrap_or_default();
                        self.push(
                            "Tool",
                            &format!("{} {input}", payload["name"].as_str().unwrap_or_default()),
                        );
                    }
                    Some("function_call_output" | "custom_tool_call_output") => {
                        self.content("Tool", &payload["output"]);
                    }
                    _ => {}
                }
            }
            return;
        }
        if record["isSidechain"] == true && !self.sidechain {
            return;
        }
        if record["sessionId"] == id && self.directory.is_none() {
            self.directory = record["cwd"].as_str().map(str::to_owned);
        }
        match kind {
            "custom-title" | "ai-title" => {
                if let Some(title) = record["customTitle"]
                    .as_str()
                    .or_else(|| record["aiTitle"].as_str())
                {
                    self.title = Some(short(title));
                }
            }
            "user" | "assistant" if record["isMeta"] != true => self.message(&record["message"]),
            _ => {}
        }
    }

    fn message(&mut self, message: &Value) {
        let role = match message["role"].as_str() {
            Some("user") => "You",
            Some("assistant") => "Agent",
            _ => return,
        };
        self.content(role, &message["content"]);
    }

    fn content(&mut self, role: &'static str, content: &Value) {
        if let Some(text) = content.as_str() {
            self.push(role, text);
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                match block["type"].as_str() {
                    Some("image" | "input_image") if role == "You" => {
                        let data = block["image_url"]
                            .as_str()
                            .and_then(|url| url.strip_prefix("data:image/png;base64,"))
                            .or_else(|| block["source"]["data"].as_str());
                        let hash = data.and_then(crate::session::live::images::image_hash);
                        self.push("Image", hash.as_deref().unwrap_or("image"));
                    }
                    Some("text" | "input_text" | "output_text") => {
                        if let Some(text) = block["text"].as_str() {
                            self.push(role, text);
                        }
                    }
                    Some("tool_use") => self.push(
                        "Tool",
                        &format!(
                            "{} {}",
                            block["name"].as_str().unwrap_or_default(),
                            block["input"]
                        ),
                    ),
                    Some("tool_result") => self.content("Tool", &block["content"]),
                    _ => {}
                }
            }
        }
    }

    fn push(&mut self, role: &'static str, text: &str) {
        let mut text = text.trim();
        if role == "You" {
            if let Some((_, request)) = text.split_once("## My request for Codex:") {
                text = request.trim();
            } else if [
                "<environment_context>",
                "<permissions instructions>",
                "# AGENTS.md instructions",
                "<skills_instructions>",
                "<local-command-caveat>",
            ]
            .iter()
            .any(|prefix| text.starts_with(prefix))
            {
                return;
            }
        }
        if text.is_empty() {
            return;
        }
        if role == "You" && self.first.is_none() {
            self.first = Some(short(text));
        }
        // Keep a page of tool output bounded even for a multi-MB patch.
        while !text.is_empty() {
            let (part, rest) = text.split_at(text.floor_char_boundary(8192));
            self.messages.push((role, part.to_owned()));
            text = rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(payload: Value) -> Option<String> {
        let id = "01a28faa-04cf-7440-82b4-ffbaeef225f1";
        let mut payload = payload;
        payload["id"] = id.into();
        let line = serde_json::json!({"type": "session_meta", "payload": payload});
        let mut batch = Batch::default();
        batch.record("codex", id, &serde_json::to_vec(&line).unwrap());
        batch.title
    }

    #[test]
    fn codex_subagents_are_titled_from_their_header() {
        let spawned = serde_json::json!({
            "thread_source": "subagent",
            "source": {"subagent": {"thread_spawn": {
                "parent_thread_id": "01a28247-da2e-7220-a389-1a841bbd976b",
                "agent_path": "/root/cutover_review",
                "agent_nickname": "Pauli"
            }}}
        });
        assert_eq!(
            title(spawned).as_deref(),
            Some("Sub-agent cutover review (Pauli)")
        );
        let kind_only = serde_json::json!({"source": {"subagent": "review"}});
        assert_eq!(title(kind_only).as_deref(), Some("Sub-agent review"));
        let top_level = serde_json::json!({
            "thread_source": "subagent", "agent_path": "/root/a/deep_task/"
        });
        assert_eq!(title(top_level).as_deref(), Some("Sub-agent deep task"));
        let user_thread = serde_json::json!({"source": "vscode", "thread_source": "user"});
        assert_eq!(title(user_thread), None);
    }
}
