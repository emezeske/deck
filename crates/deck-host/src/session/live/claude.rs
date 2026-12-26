//! Claude Code owns authentication, project settings, hooks and transcript
//! persistence. Keep its stream-json control IDs local to this process.
use super::{
    Owner,
    runtime::{Backend, Input, Runtime, Threads, lock, notice, short, show, string},
    status::{Kind, Seen, Tracker},
    wire,
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceInfo,
    control::Project,
    live::{
        AgentAction, Ask, Choice, Decision, Driver, Event, ItemKind, Launch, Model, OWN_TURN,
        Phase, Provider, Question, Selection, TaskKind, Work,
    },
    paths,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn open(
    info: &SurfaceInfo,
    project: Option<&Project>,
    generation: &str,
    sink: Arc<Mutex<super::super::Sink>>,
    cancelled: &AtomicBool,
) -> anyhow::Result<Owner> {
    let host = paths::host_dir()?;
    let record = crate::state::load(&host)?
        .surfaces
        .into_iter()
        .find(|r| r.id == info.id && r.kind == info.kind)
        .context("Claude tab closed")?;
    let session = record
        .agent_session
        .clone()
        .context("missing Claude identity")?;
    uuid::Uuid::parse_str(&session)?;
    let mut owner = Owner::reserve(
        &host,
        Launch {
            provider: Provider::Claude,
            conversation: session.clone(),
            generation: generation.to_owned(),
        },
        true,
    )?;
    // No `-p`: piped stream-json implies it, and Anthropic has announced that
    // `-p` will come to mean `--bare`, which ignores the plan's sign-in,
    // CLAUDE.md, hooks and MCP servers.
    let mut args = vec![
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--replay-user-messages",
        "--forward-subagent-text",
        "--permission-prompts",
        "host",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        "bypassPermissions",
        "--append-system-prompt",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    args.push(crate::starter::instructions(&record, project)?);
    let (arguments, unsubmitted) = crate::starter::native_claude_arguments(&host, &record)?;
    let source = arguments
        .windows(2)
        .find(|pair| pair[0] == "--resume")
        .map(|p| p[1].clone());
    let mut needs_title = unsubmitted.is_some();
    let mut original_prompt = None;
    if let Some(source) = source {
        let topic = history(&mut *lock(&owner.driver)?, &source)?;
        if source == session {
            match topic {
                Topic::Named(name) => sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .thread_name(&name),
                Topic::Untitled(prompt) => {
                    original_prompt = prompt;
                    needs_title = true;
                }
                Topic::Partial => {}
            }
        }
    }
    args.extend(arguments);
    let mut threads = Threads::default();
    let (send, input) = mpsc::sync_channel(32);
    let (child, write) = wire::spawn(info, project, "claude", &args, send.clone(), &mut threads)?;
    let mut worker = Worker {
        session,
        input,
        write,
        sink,
        needs_title: needs_title && record.custom_title.is_none(),
        unsubmitted,
        pending: BTreeMap::new(),
        returned: Vec::new(),
        queue: VecDeque::new(),
        inflight: None,
        interrupted: false,
        blocks: BTreeMap::new(),
        status: Tracker::default(),
        delegations: BTreeMap::new(),
        workflows: BTreeMap::new(),
        foreground: BTreeMap::new(),
        offered: Value::Null,
        wakeup: None,
    };
    // On startup failure stop the process group before closing stdin.
    let process = child;
    worker.send(
        json!({"type":"control_request","request_id":"deck","request":{"subtype":"initialize"}}),
    )?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "Claude launch cancelled"
        );
        ensure!(Instant::now() < deadline, "Claude initialization timed out");
        match worker.input.recv_timeout(Duration::from_millis(50)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Input::Failure(error)) => bail!("{error}"),
            Ok(Input::Record(value))
                if value["type"] == "control_response"
                    && value["response"]["request_id"] == "deck" =>
            {
                let response = &value["response"];
                ensure!(
                    response["subtype"] == "success",
                    "Claude initialization failed: {}",
                    response["error"]
                );
                let hello = &response["response"];
                ensure!(
                    hello["claude_code_version"].is_string(),
                    "unsupported Claude handshake"
                );
                super::super::record_version(
                    info.id,
                    generation,
                    hello["claude_code_version"].as_str(),
                );
                let models = choices(hello);
                worker.offered = hello["models"].clone();
                let mut driver = lock(&owner.driver)?;
                driver.update_agent(|state| {
                    state.models = models;
                    if state.models.is_empty() {
                        state.model_error = Some("Claude returned no available models".into());
                    }
                })?;
                drop(driver);
                // The selectors name what the session runs, never "Default":
                // ask before the first turn.
                worker.request_settings();
            }
            Ok(Input::Record(value))
                if value["type"] == "control_response"
                    && value["response"]["request_id"] == SETTINGS =>
            {
                worker.settings(&mut *lock(&owner.driver)?, &value["response"])?;
                break;
            }
            Ok(Input::Record(value)) => worker.event(&mut *lock(&owner.driver)?, &value)?,
            _ => bail!("Claude exited during startup"),
        }
    }
    if let Some(prompt) = original_prompt {
        worker.request_title(&prompt);
    }
    // A resumed conversation already fills part of the window.
    worker.request_context();
    owner.start(Box::new(Runtime {
        _process: process,
        send,
        worker: Some(worker),
        threads,
    }))?;
    Ok(owner)
}

const SETTINGS: &str = "deck-settings";
/// How many unclear commands one agent gets back to rewrite within
/// `REWRITE_WINDOW` before the user is asked: by then it is stuck.
const REWRITES: usize = 2;
const REWRITE_WINDOW: Duration = Duration::from_mins(5);
/// The status entry for a self-paced loop's next wakeup.
const WAKEUP: &str = "scheduled-wakeup";

fn milliseconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The model and effort Claude applies, from `get_settings`, matched to an
/// entry of the handshake's model list: the entry named by that model, else
/// the alias resolving to it. Claude reports the applied model by its full
/// name (`claude-opus-5-6`), while the list may only offer an alias for it
/// (`opus`).
fn applied(offered: &Value, settings: &Value) -> Option<Selection> {
    let applied = &settings["applied"];
    let model = applied["model"].as_str().filter(|m| !m.is_empty())?;
    let entries = offered.as_array().map_or(&[][..], Vec::as_slice);
    let name = entries
        .iter()
        .find(|item| item["value"] == model)
        .or_else(|| {
            entries
                .iter()
                .find(|item| item["value"] != "default" && item["resolvedModel"] == model)
        })
        .map_or(model, |item| string(item, "value"));
    Some(Selection {
        model: name.into(),
        effort: applied["effort"]
            .as_str()
            .filter(|e| !e.is_empty())
            .map(str::to_owned),
    })
}

fn choices(hello: &Value) -> Vec<Model> {
    hello["models"]
        .as_array()
        .into_iter()
        .flatten()
        .take(100)
        .filter_map(|item| {
            let name = string(item, "value");
            // "default" stands for another entry; the selector shows that
            // entry by name instead (`applied`).
            if name.is_empty() || name.len() > 128 || name == "default" {
                return None;
            }
            let efforts = item["supportedEffortLevels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| s.len() <= 32)
                .take(16)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let label = string(item, "displayName");
            Some(Model {
                name: name.into(),
                label: if label.is_empty() || label.len() > 128 {
                    name
                } else {
                    label
                }
                .into(),
                default_effort: None,
                efforts,
            })
        })
        .collect()
}

enum Topic {
    Named(String),
    Untitled(Option<String>),
    Partial,
}

fn title_prompt(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && !text.starts_with('/')
        && deck_protocol::control::inbox_label(text).is_none()
}

fn history(driver: &mut Driver, id: &str) -> anyhow::Result<Topic> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let path = crate::agents::claude_transcript(id).context("Claude transcript missing")?;
    let mut file = std::fs::File::open(path)?;
    let limit = 4 * 1024 * 1024;
    let offset = file.metadata()?.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    let mut batch = crate::workbench::archive::transcript::Batch::default();
    for line in bytes.split(|b| *b == b'\n') {
        batch.record("claude", id, line);
    }
    if offset > 0 {
        notice(driver, "Earlier messages are in History")?;
    }
    let mut prompt = None;
    for (index, (role, text)) in batch.messages.into_iter().enumerate() {
        if prompt.is_none() && role == "You" && title_prompt(&text) {
            prompt = Some(short(&text));
        }
        show(
            driver,
            &format!("history-{index}"),
            match role {
                "You" => ItemKind::User,
                "Agent" => ItemKind::Assistant,
                "Image" => ItemKind::Image,
                _ => ItemKind::Tool,
            },
            &text,
        )?;
    }
    Ok(match batch.title {
        Some(name) => Topic::Named(name),
        None if offset == 0 => Topic::Untitled(prompt),
        None => Topic::Partial,
    })
}

struct Request {
    id: String,
    input: Value,
}

enum Waiting {
    Message(Option<[u8; 32]>),
    Interrupt(String),
    Configure {
        selection: Selection,
        text: String,
        effort: bool,
        images: Vec<String>,
        ack: Option<[u8; 32]>,
    },
}

struct Worker {
    session: String,
    sink: Arc<Mutex<super::super::Sink>>,
    input: Receiver<Input>,
    write: SyncSender<Value>,
    needs_title: bool,
    unsubmitted: Option<std::path::PathBuf>,
    pending: BTreeMap<u64, Request>,
    /// Unclear commands recently sent back, by the sub-agent that wrote each
    /// (empty for the main agent), so that parallel agents do not use up
    /// each other's rewrites.
    returned: Vec<(String, Instant)>,
    queue: VecDeque<String>,
    inflight: Option<(String, Instant, Waiting)>,
    interrupted: bool,
    blocks: BTreeMap<String, usize>,
    status: Tracker,
    /// Agent tool calls by tool use ID: the ID the tracker now knows the
    /// sub-agent by, and whether the call asked for the background. A
    /// background call's result only says it launched; its task
    /// notification ends it.
    delegations: BTreeMap<String, (String, bool)>,
    /// The agents each running workflow has started, by the workflow's task.
    workflows: BTreeMap<String, BTreeSet<String>>,
    /// Descriptions of running commands that a tool call waits for, by
    /// task. Claude reports them like background ones.
    foreground: BTreeMap<String, String>,
    /// The handshake's model list, which names the alias for each model.
    offered: Value,
    /// When a self-paced loop's next wakeup is due, in Unix milliseconds.
    /// Claude does not restore it on resume, so the session counts as busy
    /// until it has fired.
    wakeup: Option<u64>,
}

impl Backend for Worker {
    fn disconnected(&self) {
        self.activity("failed");
    }
    fn run(&mut self, driver: &Mutex<Driver>) -> anyhow::Result<()> {
        loop {
            let activity = lock(driver)?.activity();
            self.activity(activity);
            let wait = if let Some((_, deadline, _)) = &self.inflight {
                let left = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !left.is_zero(),
                    "Claude command timed out, delivery unknown"
                );
                left
            } else {
                Duration::from_secs(60)
            };
            let input = match self.input.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                result => result?,
            };
            let mut driver = lock(driver)?;
            match input {
                Input::Failure(error) => bail!("{error}"),
                Input::Command(command, turn, images) => {
                    self.command(&mut driver, command, turn.as_deref(), images)?;
                }
                Input::Record(value) => self.event(&mut driver, &value)?,
                Input::Answer(ticket, decision) => self.answer(ticket, decision)?,
            }
        }
    }
}

impl Worker {
    fn activity(&self, state: &str) {
        self.sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activity(&self.session, state);
    }
    fn send(&self, message: Value) -> anyhow::Result<()> {
        self.write
            .try_send(message)
            .map_err(|_| anyhow::anyhow!("Claude pipe blocked or closed"))
    }
    fn command(
        &mut self,
        driver: &mut Driver,
        command: AgentAction,
        turn: Option<&str>,
        images: Vec<String>,
    ) -> anyhow::Result<()> {
        ensure!(self.inflight.is_none(), "overlapping Claude controls");
        if turn != self.queue.front().map(String::as_str)
            || self.queue.len() >= 256 && matches!(command, AgentAction::Queue(_))
        {
            notice(
                driver,
                if self.queue.len() >= 256 {
                    "Claude queue full"
                } else {
                    "Claude changed turns before the action arrived"
                },
            )?;
            if let AgentAction::Queue(text) | AgentAction::Send { text, .. } = command {
                unsent(driver, &text)?;
            }
            driver.finish_submission(false)?;
            return driver.update_agent(|s| s.submitting = false);
        }
        let (text, selection, ack) = match command {
            AgentAction::Send { text, selection } => (text, selection, None),
            AgentAction::Queue(text) => (text, None, None),
            AgentAction::Inbox(digest, selection) => (
                deck_protocol::control::inbox_prompt(&digest),
                selection,
                Some(digest),
            ),
            AgentAction::Stop => {
                return self.control(
                    &json!({"subtype":"interrupt"}),
                    Waiting::Interrupt(turn.context("missing Claude turn")?.into()),
                );
            }
            AgentAction::Steer(_) => bail!("Claude does not support steering"),
        };
        if let Some(selection) = selection {
            self.control(
                &json!({"subtype":"set_model","model":selection.model}),
                Waiting::Configure {
                    selection,
                    text,
                    effort: false,
                    images,
                    ack,
                },
            )
        } else {
            self.message(driver, &text, ack, images)
        }
    }
    fn control(&mut self, request: &Value, waiting: Waiting) -> anyhow::Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        self.send(json!({"type":"control_request","request_id":id,"request":request}))?;
        self.inflight = Some((id, Instant::now() + TIMEOUT, waiting));
        Ok(())
    }
    fn message(
        &mut self,
        driver: &mut Driver,
        text: &str,
        ack: Option<[u8; 32]>,
        images: Vec<String>,
    ) -> anyhow::Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        if let Some(path) = self.unsubmitted.take() {
            std::fs::remove_file(path)?;
        }
        let mut blocks = vec![json!({"type":"text","text":text})];
        let hashes = driver
            .submitted_images()
            .iter()
            .map(|picture| picture.hash)
            .collect::<Vec<_>>();
        ensure!(
            hashes.len() == images.len(),
            "Missing Claude upload metadata"
        );
        for data in images {
            blocks.push(json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}));
        }
        self.send(json!({"type":"user","uuid":id,"session_id":self.session,"message":{"role":"user","content":blocks},"parent_tool_use_id":null}))?;
        for (index, hash) in hashes.into_iter().enumerate() {
            show(
                driver,
                &format!("picture-{index}-{id}"),
                ItemKind::Image,
                blake3::Hash::from_bytes(hash).to_hex().as_str(),
            )?;
        }
        show(driver, &id, ItemKind::User, text)?;
        self.inflight = Some((id, Instant::now() + TIMEOUT, Waiting::Message(ack)));
        if ack.is_none() {
            self.request_title(text);
        }
        Ok(())
    }
    fn request_title(&mut self, text: &str) {
        if self.needs_title && title_prompt(text) {
            // This independent control must never replace the user message's
            // acknowledgement or hold up queueing and interruption.
            self.needs_title = false;
            if let Err(error) = self.send(json!({
                "type":"control_request", "request_id":"deck-title",
                "request":{"subtype":"generate_session_title", "description":short(text), "persist":true}
            })) {
                tracing::warn!(%error, "requesting Claude session title");
            }
        }
    }
    /// Claude's own measure, the one `/context` shows. Asked independently,
    /// like the title, so it never holds up a message or an interrupt.
    fn request_context(&self) {
        if let Err(error) = self.send(json!({
            "type":"control_request", "request_id":"deck-context",
            "request":{"subtype":"get_context_usage", "detail":"summary"}
        })) {
            tracing::warn!(%error, "requesting Claude context usage");
        }
    }

    /// The model and effort Claude applies. Asked at startup and after each
    /// turn, since `/model` or `/effort` typed in the conversation changes
    /// them without Deck's selectors.
    fn request_settings(&self) {
        if let Err(error) = self.send(json!({
            "type":"control_request", "request_id":SETTINGS,
            "request":{"subtype":"get_settings"}
        })) {
            tracing::warn!(%error, "requesting Claude settings");
        }
    }

    fn settings(&self, driver: &mut Driver, response: &Value) -> anyhow::Result<()> {
        let selection = (response["subtype"] == "success")
            .then(|| applied(&self.offered, &response["response"]))
            .flatten();
        driver.update_agent(|state| match selection {
            Some(selection) => state.selected = selection,
            None => {
                state.model_error =
                    Some("Claude did not report its model. Update Claude Code.".into());
            }
        })
    }

    /// A sub-agent appears first as an Agent tool call. Its task events, if
    /// any, later rename it to the task ID, which names its transcript.
    fn delegate(&mut self, driver: &mut Driver, block: &Value) -> anyhow::Result<()> {
        let id = string(block, "id");
        if id.is_empty() || id.len() > 256 || self.delegations.contains_key(id) {
            return Ok(());
        }
        // Bound the map even if results never arrive for some calls.
        if self.delegations.len() >= 256 {
            self.delegations.pop_first();
        }
        let input = &block["input"];
        let background = input["run_in_background"] == true;
        self.delegations
            .insert(id.to_owned(), (id.to_owned(), background));
        self.status.start(
            Kind::Subagent,
            id,
            None,
            string(input, "description"),
            Seen::Live,
        );
        self.status.publish(driver)
    }

    fn schedule(&mut self, driver: &mut Driver, input: &Value) -> anyhow::Result<()> {
        if input["stop"] == true {
            return self.woke(driver);
        }
        // The call's result has the actual time. Until then assume a late
        // one: Claude clamps the delay, then rounds up to a whole minute.
        let seconds = input["delaySeconds"].as_f64().unwrap_or_default();
        let late = Duration::from_secs_f64(seconds.clamp(60., 3600.) + 120.);
        self.wakeup = Some(milliseconds().saturating_add(u64::try_from(late.as_millis())?));
        let title = format!("Scheduled wakeup. {}", string(input, "reason"));
        self.status
            .start(Kind::Command, WAKEUP, None, title.trim_end(), Seen::Live);
        self.status.publish(driver)
    }

    /// The pending wakeup fired or was cancelled.
    fn woke(&mut self, driver: &mut Driver) -> anyhow::Result<()> {
        self.wakeup = None;
        self.status.finish(Kind::Command, WAKEUP, Seen::Live);
        self.status.publish(driver)
    }

    fn task(
        &mut self,
        driver: &mut Driver,
        v: &Value,
        id: &str,
        kind: TaskKind,
    ) -> anyhow::Result<()> {
        if self.workflow(id, &v["workflow_progress"]) {
            self.status.publish(driver)?;
        }
        if string(v, "subtype") == "task_started" {
            let kind = match kind {
                TaskKind::Agent => Kind::Subagent,
                // Monitors and workflows also die with the process, so they
                // count as background work whatever type Claude gives them.
                TaskKind::Command | TaskKind::Other => Kind::Command,
            };
            let call = string(v, "tool_use_id");
            let alias = (!call.is_empty()).then_some(call);
            self.status
                .start(kind, id, alias, string(v, "description"), Seen::Live);
            if let Some((current, _)) = self.delegations.get_mut(call) {
                id.clone_into(current);
            }
        } else if matches!(
            string(v, "status"),
            "completed" | "failed" | "stopped" | "killed" | "cancelled"
        ) {
            // The completion often omits the type task_started gave, so
            // the ID alone decides which entry ends.
            self.status.finish(Kind::Subagent, id, Seen::Live);
            self.status.finish(Kind::Command, id, Seen::Live);
            // A stopped workflow does not report its agents' ends.
            for agent in self.workflows.remove(id).unwrap_or_default() {
                self.status.finish(Kind::Subagent, &agent, Seen::Live);
            }
        } else {
            return Ok(());
        }
        self.status.publish(driver)
    }

    /// Whether a workflow's report changed its agents. It lists all of them
    /// each time, and one still in the queue has no ID.
    fn workflow(&mut self, task: &str, progress: &Value) -> bool {
        let mut changed = false;
        for row in progress.as_array().into_iter().flatten() {
            let id = string(row, "agentId");
            if row["type"] != "workflow_agent" || id.is_empty() || id.len() > 256 {
                continue;
            }
            let ended =
                matches!(string(row, "state"), "done" | "error") || row["durationMs"].is_u64();
            let seconds = |key: &str| row[key].as_u64().map(|time| time / 1000);
            changed |= self.status.report(Work {
                id: id.into(),
                title: string(row, "label").into(),
                running: !ended,
                started: seconds("startedAt"),
                finished: ended.then(|| seconds("lastProgressAt")).flatten(),
            });
            if self.workflows.len() >= 64 && !self.workflows.contains_key(task) {
                self.workflows.pop_first();
            }
            self.workflows
                .entry(task.into())
                .or_default()
                .insert(id.into());
        }
        changed
    }

    /// Whether a task is a command that a tool call waits for, which shows
    /// it already. A sub-agent runs hundreds of them.
    fn in_foreground(&mut self, v: &Value, id: &str) -> bool {
        if string(v, "subtype") == "task_started"
            && v["task_type"] == "local_bash"
            && v["is_backgrounded"] == false
        {
            if self.foreground.len() >= 256 {
                self.foreground.pop_first();
            }
            self.foreground
                .insert(id.into(), string(v, "description").into());
            return true;
        }
        if string(v, "subtype") == "task_notification" {
            return self.foreground.remove(id).is_some();
        }
        self.foreground.contains_key(id)
    }

    fn response(&mut self, driver: &mut Driver, response: &Value) -> anyhow::Result<()> {
        if response["request_id"] == SETTINGS {
            return self.settings(driver, response);
        }
        if response["request_id"] == "deck-context" {
            let usage = &response["response"];
            if response["subtype"] == "success"
                && let (Some(used), Some(window)) =
                    (usage["totalTokens"].as_u64(), usage["maxTokens"].as_u64())
            {
                self.status.context(used, window);
                self.status.publish(driver)?;
            } else {
                tracing::warn!(error = %response["error"], "Claude did not report context usage");
            }
            return Ok(());
        }
        if response["request_id"] == "deck-title" {
            if response["subtype"] == "success"
                && let Some(name) = response["response"]["title"].as_str()
            {
                self.sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .thread_name(name);
            } else {
                tracing::warn!("Claude did not generate a session title");
            }
            return Ok(());
        }
        if !self.inflight.as_ref().is_some_and(|(id, _, what)| {
            response["request_id"] == *id && !matches!(what, Waiting::Message(_))
        }) {
            return Ok(());
        }
        let (_, _, waiting) = self.inflight.take().context("Claude control missing")?;
        if response["subtype"] != "success" {
            notice(
                driver,
                &format!("Claude refused the request. {}", string(response, "error")),
            )?;
            if let Waiting::Configure {
                text, ack: None, ..
            } = waiting
            {
                unsent(driver, &text)?;
            }
            driver.finish_submission(false)?;
            return driver.update_agent(|s| s.submitting = false);
        }
        {
            match waiting {
                Waiting::Configure {
                    selection,
                    text,
                    effort,
                    images,
                    ack,
                } => {
                    if !effort {
                        // set_model already succeeded. If the second control fails,
                        // the previous model must be reapplied before using it.
                        driver.update_agent(|state| {
                            state.selected.model.clone_from(&selection.model);
                        })?;
                        // Claude retains the last effort across model changes.
                        // Null restores its default. An environment override
                        // wins even after a successful effort acknowledgement.
                        let settings = json!({
                            "effortLevel": selection.effort,
                            "env": {"CLAUDE_CODE_EFFORT_LEVEL": ""}
                        });
                        return self.control(
                            &json!({"subtype":"apply_flag_settings","settings":settings}),
                            Waiting::Configure {
                                selection,
                                text,
                                images,
                                effort: true,
                                ack,
                            },
                        );
                    }
                    driver.update_agent(|state| state.selected = selection)?;
                    return self.message(driver, &text, ack, images);
                }
                Waiting::Interrupt(turn) => {
                    if self.queue.front() == Some(&turn) {
                        self.interrupted = true;
                        self.cancel(driver);
                    }
                }
                Waiting::Message(_) => bail!("unexpected Claude acknowledgement"),
            }
        }
        driver.update_agent(|s| s.submitting = false)
    }
    fn lifecycle(&mut self, driver: &mut Driver, id: &str, state: &str) -> anyhow::Result<()> {
        if matches!(state, "queued" | "started")
            && self
                .inflight
                .as_ref()
                .is_some_and(|(key, _, what)| key == id && matches!(what, Waiting::Message(_)))
        {
            let Some((_, _, Waiting::Message(ack))) = self.inflight.take() else {
                bail!("Claude command missing")
            };
            self.queue.push_back(id.into());
            driver.finish_submission(true)?;
            driver.update_agent(|s| {
                s.submitting = false;
                s.turn = self.queue.front().cloned();
                if ack.is_some() {
                    s.inbox_ack = ack;
                }
            })?;
        }
        if matches!(state, "completed" | "cancelled" | "failed") {
            if self.queue.front().is_some_and(|key| key == id) {
                self.interrupted = false;
            }
            self.queue.retain(|key| key != id);
            driver.update_agent(|s| s.turn = self.queue.front().cloned())?;
        }
        Ok(())
    }
    fn event(&mut self, driver: &mut Driver, v: &Value) -> anyhow::Result<()> {
        if let Some(session) = v["session_id"].as_str().filter(|s| !s.is_empty()) {
            ensure!(session == self.session, "Claude changed session identity");
        }
        let child = v["parent_tool_use_id"].is_string();
        let key = string(v, "uuid");
        match string(v, "type") {
            "control_response" => self.response(driver, &v["response"])?,
            "control_request" => self.ask(driver, v)?,
            "control_cancel_request" => {
                self.pending.retain(|ticket, r| {
                    if v["request_id"] == r.id {
                        driver.cancel(*ticket);
                        false
                    } else {
                        true
                    }
                });
            }
            // Claude opens every turn with an init record. Only a message Deck
            // sent has a queue entry, so nothing else shows that Claude is
            // working in a turn it started itself.
            "system" if string(v, "subtype") == "init" && self.queue.is_empty() => {
                self.status.start(
                    Kind::Command,
                    OWN_TURN,
                    None,
                    "Continuing on its own",
                    Seen::Live,
                );
                self.status.publish(driver)?;
            }
            "command_lifecycle" if !child => {
                // A newer wakeup can be set while an older one waits to run.
                if v["wakeup_source"] == "loop_wakeup"
                    && let Some(due) = self.wakeup
                    && v["scheduled_for"].as_u64().is_none_or(|time| time == due)
                {
                    self.woke(driver)?;
                }
                self.lifecycle(driver, string(v, "command_uuid"), string(v, "state"))?;
            }
            "stream_event" if !child => {
                let event = &v["event"];
                match string(event, "type") {
                    "content_block_start" => match string(&event["content_block"], "type") {
                        "thinking" | "redacted_thinking" => driver.phase(Phase::Thinking),
                        "text" => driver.phase(Phase::Writing),
                        _ => {}
                    },
                    "content_block_delta" => match string(&event["delta"], "type") {
                        "thinking_delta" => driver.phase(Phase::Thinking),
                        "text_delta" => driver.phase(Phase::Writing),
                        _ => {}
                    },
                    _ => {}
                }
                let id = string(v, "api_message_id");
                if !id.is_empty() && id.len() < 192 {
                    let index = event["index"].as_u64().unwrap_or_default();
                    if event["type"] == "content_block_start" {
                        ensure!(
                            self.blocks.len() < 256,
                            "too many unfinished Claude messages"
                        );
                        self.blocks.insert(id.into(), usize::try_from(index)?);
                    }
                    if event["delta"]["type"] == "text_delta" {
                        let mut rest = string(&event["delta"], "text");
                        while !rest.is_empty() {
                            let (delta, tail) =
                                rest.split_at(rest.floor_char_boundary(rest.len().min(8192)));
                            driver.publish(Event::Text {
                                item: format!("{id}-{index}"),
                                delta: delta.into(),
                            })?;
                            rest = tail;
                        }
                    }
                    if event["type"] == "message_stop" {
                        self.blocks.remove(id);
                    }
                }
            }
            "assistant" | "user" => {
                if !child
                    && self.wakeup.is_some()
                    && let Some(time) = v["tool_use_result"]["scheduledFor"].as_u64()
                {
                    self.wakeup = Some(time);
                }
                let message = &v["message"];
                let id = string(message, "id");
                let index = self.blocks.get(id).copied().unwrap_or_default();
                for (i, block) in message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if !child {
                        match string(block, "type") {
                            "tool_use" => {
                                let phase = match string(block, "name") {
                                    "Bash" | "PowerShell" => Phase::Command,
                                    "Read" => Phase::Reading,
                                    "Edit" | "Write" | "NotebookEdit" => Phase::Editing,
                                    "Grep" | "Glob" | "WebSearch" | "WebFetch" => Phase::Searching,
                                    "Agent" | "Task" => Phase::Agent,
                                    "TaskOutput" | "Sleep" => Phase::Waiting,
                                    _ => Phase::Tool,
                                };
                                driver.start_tool(string(block, "id"), phase);
                                if string(block, "name") == "ScheduleWakeup" {
                                    self.schedule(driver, &block["input"])?;
                                }
                                if phase == Phase::Agent {
                                    self.delegate(driver, block)?;
                                }
                            }
                            "tool_result" => {
                                let id = string(block, "tool_use_id");
                                driver.finish_tool(id);
                                // Claude also runs one in the background
                                // unasked, which only the result tells.
                                let launched = v["tool_use_result"]["isAsync"] == true;
                                if let Some((current, background)) = self.delegations.remove(id)
                                    && !background
                                    && !launched
                                {
                                    self.status.finish(Kind::Subagent, &current, Seen::Live);
                                    self.status.publish(driver)?;
                                }
                            }
                            _ => {}
                        }
                    }
                    let item = if !child && !id.is_empty() && id.len() < 192 {
                        format!("{id}-{}", index.saturating_add(i))
                    } else {
                        format!("{key}-{i}")
                    };
                    match string(block, "type") {
                        "text" if v["type"] == "assistant" => show(
                            driver,
                            &item,
                            if child {
                                ItemKind::Subagent
                            } else {
                                ItemKind::Assistant
                            },
                            string(block, "text"),
                        )?,
                        "tool_use" => show(
                            driver,
                            &item,
                            ItemKind::Tool,
                            &short(&format!("{} {}", string(block, "name"), block["input"])),
                        )?,
                        "tool_result" => show(
                            driver,
                            &item,
                            ItemKind::Tool,
                            &short(&block["content"].to_string()),
                        )?,
                        _ => {}
                    }
                }
            }
            "system"
                if matches!(
                    string(v, "subtype"),
                    "task_started" | "task_progress" | "task_notification"
                ) =>
            {
                let task = string(v, "task_id");
                let status = [
                    string(v, "status"),
                    string(v, "description"),
                    string(v, "summary"),
                ]
                .join(" ");
                if !task.is_empty() && task.len() <= 256 && !self.in_foreground(v, task) {
                    let kind = match string(v, "task_type") {
                        "local_agent" | "remote_agent" => TaskKind::Agent,
                        "local_bash" => TaskKind::Command,
                        _ => TaskKind::Other,
                    };
                    driver.publish(Event::BackgroundTask {
                        kind,
                        task: task.into(),
                        status: short(status.trim()),
                    })?;
                    self.task(driver, v, task, kind)?;
                }
            }
            // A command moved to the background while it ran.
            "system"
                if string(v, "subtype") == "task_updated"
                    && v["patch"]["is_backgrounded"] == true =>
            {
                let task = string(v, "task_id");
                if let Some(description) = self.foreground.remove(task) {
                    driver.publish(Event::BackgroundTask {
                        kind: TaskKind::Command,
                        task: task.into(),
                        status: short(&description),
                    })?;
                    self.status
                        .start(Kind::Command, task, None, &description, Seen::Live);
                    self.status.publish(driver)?;
                }
            }
            "result" if !child => {
                if self.interrupted {
                    notice(driver, "Stopped")?;
                    self.interrupted = false;
                } else if v["is_error"] == true {
                    let error = string(v, "result");
                    notice(
                        driver,
                        &if error.is_empty() {
                            format!("Claude failed. {}", v["errors"])
                        } else {
                            error.to_owned()
                        },
                    )?;
                }
                self.cancel(driver);
                self.blocks.clear();
                if self.status.finish(Kind::Command, OWN_TURN, Seen::Live) {
                    self.status.publish(driver)?;
                }
                // For a Claude that does not say when a wakeup fires, and for
                // one that never started. A turn that ends after the due time
                // was the wakeup, or followed it. One that scheduled another
                // moved the time.
                if self.wakeup.is_some_and(|due| due <= milliseconds()) {
                    self.woke(driver)?;
                }
                self.request_context();
                self.request_settings();
                // The result precedes command_lifecycle completed. Only that
                // ID-specific event can retire a turn while another is queued.
            }
            _ => {}
        }
        Ok(())
    }

    fn cancel(&mut self, driver: &mut Driver) {
        for ticket in self.pending.keys() {
            driver.cancel(*ticket);
        }
        self.pending.clear();
    }
    fn ask(&mut self, driver: &mut Driver, v: &Value) -> anyhow::Result<()> {
        let request = &v["request"];
        let id = string(v, "request_id");
        let name = string(request, "tool_name");
        let input = &request["input"];
        if !id.is_empty()
            && id.len() <= 256
            && let Some(reason) = unclear(request)
            && self.may_rewrite(string(request, "agent_id"), Instant::now())
        {
            let message = format!(
                "Deck did not run this command and did not ask the Captain. Claude Code's safety check could not tell what it would do: {reason}\n\n\
                Rewrite it so the check can tell. For a deletion, give literal full paths, without cd, variables or command output in the target. \
                When a path is only known at run time, print it first, then delete the printed path. \
                Do not delete in another way to avoid the check."
            );
            return self.send(json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{"behavior":"deny","message":message}}}));
        }
        let description = input.to_string();
        let mut record = Request {
            id: id.into(),
            input: Value::Null,
        };
        let question = if request["subtype"] != "can_use_tool"
            || !input.is_object()
            || description.len() > 8192
            || id.is_empty()
            || id.len() > 256
            || self.pending.values().any(|r| r.id == id)
        {
            None
        } else if name == "AskUserQuestion" {
            record.input = input.clone();
            asks(input)
        } else {
            record.input = input.clone();
            // In bypass mode only Claude's own safety checks still ask, so
            // the reason is what the reader needs first. It never costs the
            // request: past the driver's bound, the input goes alone.
            let reason = string(request, "decision_reason").trim();
            let explained = format!("{reason}\n\n{description}");
            Some(Question::ClaudeTool {
                name: name.into(),
                description: if reason.is_empty() || explained.len() > 8192 {
                    description
                } else {
                    explained
                },
            })
        };
        if let Some(question) = question
            && let Ok(ticket) = driver.ask(question)
        {
            self.pending.insert(ticket, record);
            return Ok(());
        }
        self.send(json!({"type":"control_response","response":{"subtype":"error","request_id":id,"error":"Unsupported request in Deck"}}))?;
        notice(driver, "Unsupported Claude request declined")
    }
    /// Whether `agent` gets its unclear command back, counting it if so. The
    /// count starts over once the user is asked.
    fn may_rewrite(&mut self, agent: &str, now: Instant) -> bool {
        self.returned
            .retain(|(_, at)| now.saturating_duration_since(*at) < REWRITE_WINDOW);
        let recent = self.returned.iter().filter(|(a, _)| a == agent).count();
        if recent >= REWRITES {
            self.returned.retain(|(a, _)| a != agent);
            return false;
        }
        self.returned.push((agent.to_owned(), now));
        true
    }
    fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()> {
        let Some(mut record) = self.pending.remove(&ticket) else {
            return Ok(());
        };
        let result = match decision {
            Decision::ClaudeAllowOnce => json!({"behavior":"allow","updatedInput":record.input}),
            Decision::ClaudeDeny => json!({"behavior":"deny","message":"Declined in Deck"}),
            Decision::Answers(answers) => {
                // Claude keys each answer by its question's text and joins
                // a multiple choice with ", ", as its own picker does.
                let mut keyed = serde_json::Map::new();
                let questions = record.input["questions"].as_array().cloned();
                for (question, answer) in questions.into_iter().flatten().zip(answers) {
                    keyed.insert(
                        string(&question, "question").into(),
                        json!(answer.join(", ")),
                    );
                }
                record.input["answers"] = Value::Object(keyed);
                json!({"behavior":"allow","updatedInput":record.input})
            }
            _ => bail!("unsupported Claude decision"),
        };
        self.send(json!({"type":"control_response","response":{"subtype":"success","request_id":record.id,"response":result}}))
    }
}

/// Why Claude's safety check stopped a shell command it could not follow, or
/// `None` when the request is for the user: anything but that check (such as
/// an `ask` rule or a hook), or a deletion whose target the check did work
/// out and found to be a system folder, a drive or the project itself.
///
/// The reasons are undocumented prose. If their wording changes, a command
/// is sent back that should have been asked about, or the reverse. Neither
/// runs it, which is why Deck never answers "allow" by itself.
fn unclear(request: &Value) -> Option<&str> {
    let reason = string(request, "decision_reason").trim();
    let shell = matches!(string(request, "tool_name"), "Bash" | "PowerShell");
    let known = ["critical path", "working directory", "mounted drive"]
        .iter()
        .any(|target| reason.contains(target));
    (request["subtype"] == "can_use_tool"
        && shell
        && request["decision_reason_type"] == "safetyCheck"
        && !reason.is_empty()
        && !known)
        .then_some(reason)
}

/// `AskUserQuestion`'s input as one questions request, or `None` when Deck
/// can't show it faithfully: a secret, a repeated question (answers are keyed
/// by its text) or one past the bounds the driver enforces.
fn asks(input: &Value) -> Option<Question> {
    let questions = input["questions"].as_array()?;
    let mut seen = std::collections::BTreeSet::new();
    let mut asks = Vec::new();
    for q in questions {
        let question = string(q, "question");
        if q["secret"] == true || q["isSecret"] == true || !seen.insert(question) {
            return None;
        }
        let options = q["options"].as_array().map_or(&[][..], Vec::as_slice);
        if options.len() > deck_protocol::live::MAX_CHOICES {
            return None;
        }
        asks.push(Ask {
            header: string(q, "header").into(),
            question: question.into(),
            options: options
                .iter()
                .map(|option| Choice {
                    label: string(option, "label").into(),
                    description: string(option, "description").into(),
                })
                .collect(),
            multiple: q["multiSelect"] == true,
        });
    }
    Some(Question::Questions(asks))
}

fn unsent(driver: &mut Driver, text: &str) -> anyhow::Result<()> {
    show(
        driver,
        &uuid::Uuid::new_v4().to_string(),
        ItemKind::Notice,
        &format!("Unsent message\n\n{text}"),
    )
}
