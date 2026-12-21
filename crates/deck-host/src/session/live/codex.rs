//! One private app-server and one serialized RPC stream per native session.
mod events;
#[cfg(test)]
mod tests;
use super::{
    runtime::{Backend, Input, Runtime, Threads, lock, notice, short, show, string},
    wire,
};

use super::Owner;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceInfo,
    control::Project,
    live::{AgentAction, Decision, Driver, Event, ItemKind, Launch, Model, Provider, Selection},
    paths,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

struct Worker {
    unsubmitted: Option<std::path::PathBuf>,
    sink: Arc<Mutex<super::super::Sink>>,
    input: Receiver<Input>,
    write: SyncSender<Value>,
    thread: String,
    selected: Selection,
    pending: BTreeMap<u64, events::Approval>,
    completed: Option<String>,
    history: Vec<Value>,
    status: super::status::Tracker,
    /// Commands of the current turn that have not finished, by item ID. The
    /// ones left when it ends keep running in the background.
    commands: BTreeMap<String, String>,
}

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
        .find(|record| record.id == info.id && record.kind == info.kind)
        .context("session closed")?;
    let instructions = crate::starter::instructions(&record, project)?;
    let resume = record.agent_session;
    let parent = record
        .forked_from
        .as_deref()
        .map(|key| key.strip_prefix("codex:").context("invalid fork source"))
        .transpose()?;
    let mut threads = Threads::default();
    let (send, input) = mpsc::sync_channel(8);
    let (child, write) = wire::spawn(
        info,
        project,
        "codex",
        &["app-server".into()],
        send.clone(),
        &mut threads,
    )?;
    let mut worker = Worker {
        unsubmitted: None,
        sink,
        input,
        write,
        thread: String::new(),
        selected: Selection::default(),
        pending: BTreeMap::new(),
        completed: None,
        history: Vec::new(),
        status: super::status::Tracker::default(),
        commands: BTreeMap::new(),
    };
    // On startup failure kill the group before closing its input.
    let process = child;
    let hello = worker.rpc(
        cancelled,
        1,
        "initialize",
        &json!({
            "clientInfo":{"name":"deck","title":"Deck","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{}
        }),
    )?;
    // The user agent reads `client/0.179.0 (platform) ...`.
    super::super::record_version(
        info.id,
        generation,
        string(&hello, "userAgent")
            .split_once('/')
            .and_then(|(_, rest)| rest.split_whitespace().next()),
    );
    worker.send(json!({"method":"initialized"}))?;
    let mut params = json!({"cwd":info.directory,"approvalPolicy":"never","sandbox":"danger-full-access","developerInstructions":instructions});
    let method = if let Some(id) = resume.as_ref() {
        params["threadId"] = json!(id);
        "thread/resume"
    } else if let Some(source) = parent {
        uuid::Uuid::parse_str(source)?;
        params["threadId"] = json!(source);
        "thread/fork"
    } else {
        "thread/start"
    };
    // Claim an existing conversation before asking Codex to load it.
    let owner = resume
        .as_ref()
        .map(|id| {
            Owner::reserve(
                &host,
                Launch {
                    provider: Provider::Codex,
                    conversation: id.clone(),
                    generation: generation.to_owned(),
                },
                true,
            )
        })
        .transpose()?;
    limit_replay(&mut params, crate::agents::codex_sessions_dir().as_deref());
    let mut result = worker.rpc(cancelled, 2, method, &params)?;
    let id = required(&result["thread"], "id")?;
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == id
            && resume.as_deref().is_none_or(|saved| saved == id)
            && parent != Some(id),
        "unexpected Codex thread"
    );
    worker.thread = id.into();
    if let Some(name) = result["thread"]["name"].as_str() {
        worker.thread_name(name);
    }
    if method != "thread/start"
        && let Some(root) = crate::agents::codex_sessions_dir()
        && let Some(path) = crate::agents::codex_transcripts(&root, id).next()
    {
        match recorded_context(&path) {
            Ok(Some((used, window))) => worker.status.context(used, window),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "reading Codex context use"),
        }
    }
    worker.selected = Selection {
        model: required(&result, "model")?.into(),
        effort: result["reasoningEffort"].as_str().map(str::to_owned),
    };
    let launch = Launch {
        provider: Provider::Codex,
        conversation: id.into(),
        generation: generation.to_owned(),
    };
    let mut owner = match owner {
        Some(owner) => owner,
        None => Owner::reserve(&host, launch, true)?,
    };
    // Codex accepts developerInstructions on a fork or resume but can
    // keep only the parent's instructions in the first model request.
    // Append to the claimed child before accepting any user or inbox turn.
    // Reassert on a fresh driver launch: history can be compacted or
    // rolled back. Reattaching to an existing driver does not come here.
    if parent.is_some() || record.resumed {
        worker.supply_checkout(cancelled, &instructions)?;
    }
    if params["excludeTurns"] == true {
        let more = worker.recent_history(cancelled)?;
        if more {
            notice(
                &mut *lock(&owner.driver)?,
                "Recent messages only. See History for the full conversation.",
            )?;
        }
    } else if let Value::Array(turns) = result["thread"]["turns"].take() {
        worker.history = turns;
    }
    if method == "thread/start" {
        let marker = super::super::pristine(&host, info.id);
        if let Some(old) = pristine_thread(&marker)?
            && old != worker.thread
        {
            let previous = Owner::reserve(
                &host,
                Launch {
                    conversation: old,
                    ..owner.launch.clone()
                },
                false,
            )?;
            owner.inherit(&previous)?;
        }
        paths::write_atomically(&marker, worker.thread.as_bytes())?;
        worker.unsubmitted = Some(marker);
    }
    lock(&owner.driver)?.update_agent(|state| state.selected = worker.selected.clone())?;
    owner.start(Box::new(Runtime {
        _process: process,
        send,
        worker: Some(worker),
        threads,
    }))?;
    Ok(owner)
}

/// The last context use a rollout recorded, as used and window tokens.
/// Codex reports token usage only during a turn, so a resumed thread would
/// show none until its next one. The count sits near the end of the file.
fn recorded_context(path: &std::path::Path) -> anyhow::Result<Option<(u64, u64)>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    const TAIL: u64 = 256 * 1024;
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let start = file.metadata()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    // Newest first. A line cut by the seek, or one still being written,
    // fails to parse and is skipped.
    Ok(bytes.split(|byte| *byte == b'\n').rev().find_map(|line| {
        let record = serde_json::from_slice::<Value>(line).ok()?;
        let info = &record["payload"]["info"];
        (record["payload"]["type"] == "token_count").then_some(())?;
        Some((
            info["last_token_usage"]["total_tokens"].as_u64()?,
            info["model_context_window"].as_u64()?,
        ))
    }))
}

// A single resume or fork reply can include every tool result. Keep rich
// replay for small transcripts with headroom under the 16 MiB record cap.
fn limit_replay(params: &mut Value, root: Option<&std::path::Path>) {
    let Some(id) = params["threadId"].as_str() else {
        return;
    };
    // Codex chooses the file by ID. A smaller copy may be found first.
    let small = root.is_some_and(|root| {
        let mut files = crate::agents::codex_transcripts(root, id).peekable();
        files.peek().is_some()
            && files.all(|path| {
                path.metadata()
                    .is_ok_and(|metadata| metadata.len() <= 8 * 1024 * 1024)
            })
    });
    if !small {
        params["excludeTurns"] = json!(true);
    }
}

fn pristine_thread(path: &std::path::Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(id) => {
            uuid::Uuid::parse_str(&id)?;
            Ok(Some(id))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn required<'a>(value: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .with_context(|| format!("missing or invalid Codex {key}"))
}

impl Worker {
    fn supply_checkout(&self, cancelled: &AtomicBool, instructions: &str) -> anyhow::Result<()> {
        self.rpc(
            cancelled,
            4,
            "thread/inject_items",
            &json!({
                "threadId": self.thread,
                "items": [{
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": instructions}]
                }]
            }),
        )
        .context("supplying Codex checkout instructions")?;
        Ok(())
    }

    fn thread_name(&self, name: &str) {
        self.sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thread_name(name);
    }

    fn activity(&self, state: &str) {
        self.sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activity(&self.thread, state);
    }
    fn send(&self, message: Value) -> anyhow::Result<()> {
        self.write
            .try_send(message)
            .map_err(|_| anyhow::anyhow!("Codex pipe blocked or closed"))
    }

    fn reject(&self, id: &Value) -> anyhow::Result<()> {
        self.send(json!({"id":id,"error":{"code":-32601,"message":"Unsupported request in Deck"}}))
    }

    fn recent_history(&mut self, cancelled: &AtomicBool) -> anyhow::Result<bool> {
        let mut page = self.rpc(cancelled, 3, "thread/turns/list", &json!({
            "threadId": self.thread, "limit": 20, "itemsView": "summary", "sortDirection": "desc"
        }))?;
        let Some(Value::Array(turns)) = page.get_mut("data") else {
            bail!("invalid Codex history page");
        };
        turns.reverse();
        self.history = std::mem::take(turns);
        Ok(page["nextCursor"].is_string())
    }

    fn rpc(
        &self,
        cancelled: &AtomicBool,
        id: u64,
        method: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        self.send(json!({"id":id,"method":method,"params":params}))?;
        // Codex can spend over a minute reading a multi-GB rollout even
        // when excluding turns. Closing the tab still cancels the wait.
        let seconds = if params["excludeTurns"] == true || method == "thread/turns/list" {
            180
        } else {
            30
        };
        let until = Instant::now() + Duration::from_secs(seconds);
        loop {
            ensure!(!cancelled.load(Ordering::Relaxed), "Codex launch cancelled");
            ensure!(Instant::now() < until, "Codex {method} timed out");
            let input = match self.input.recv_timeout(Duration::from_millis(50)) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                result => result?,
            };
            match input {
                Input::Record(value) if value.get("method").is_some() => {
                    if let Some(id) = value.get("id") {
                        self.reject(id)?;
                    }
                }
                Input::Record(mut value) => {
                    ensure!(value["id"] == id, "unexpected Codex response");
                    if let Some(error) = value.get("error") {
                        bail!("{method}: {}", error["message"]);
                    }
                    return Ok(value["result"].take());
                }
                Input::Failure(reason) => bail!("{reason}"),
                _ => bail!("unexpected Codex input during startup"),
            }
        }
    }

    fn request(
        &self,
        id: u64,
        command: &AgentAction,
        turn: Option<&str>,
        images: &[String],
    ) -> Value {
        let input =
            |text: &str| {
                let mut items = vec![json!({"type":"text","text":text,"text_elements":[]})];
                items.extend(images.iter().map(
                    |data| json!({"type":"image","url":format!("data:image/png;base64,{data}")}),
                ));
                items
            };
        let thread = &self.thread;
        let (method, params) = match command {
            AgentAction::Send { text, selection } => {
                let selected = selection.as_ref().unwrap_or(&self.selected);
                (
                    "turn/start",
                    json!({"threadId":thread,"clientUserMessageId":format!("deck-{id}"),"input":input(text),
                "model":selected.model,"effort":selected.effort}),
                )
            }
            AgentAction::Queue(_) => unreachable!("the driver only queues for Claude"),
            AgentAction::Steer(text) => (
                "turn/steer",
                json!({"threadId":thread,"expectedTurnId":turn,"input":input(text)}),
            ),
            AgentAction::Stop => ("turn/interrupt", json!({"threadId":thread,"turnId":turn})),
            AgentAction::Inbox(digest, choice) => {
                let selected = choice.as_ref().unwrap_or(&self.selected);
                (
                    "turn/start",
                    json!({"threadId":thread,"input":input(&deck_protocol::control::inbox_prompt(digest)),
                    "model":selected.model,"effort":selected.effort}),
                )
            }
        };
        json!({"id":id,"method":method,"params":params})
    }

    fn model_list(&mut self, driver: &mut Driver, reply: &Value) -> anyhow::Result<()> {
        let models = models(&reply["result"]);
        if self.selected.effort.is_none()
            && let Some(model) = models
                .iter()
                .find(|model| model.name == self.selected.model)
        {
            // Use the same explicit default for the picker and turn/start.
            self.selected.effort.clone_from(&model.default_effort);
        }
        driver.update_agent(|state| {
            if models.is_empty() {
                state.model_error = Some(if reply.get("error").is_some() {
                    "Codex could not list models".into()
                } else {
                    "Codex returned no available models".into()
                });
            }
            state.selected.clone_from(&self.selected);
            state.models = models;
        })
    }
}

impl Backend for Worker {
    fn disconnected(&self) {
        self.activity("failed");
    }
    fn run(&mut self, driver: &Mutex<Driver>) -> anyhow::Result<()> {
        self.send(json!({"id":0,"method":"model/list","params":{"limit":100}}))?;
        let mut model_deadline = Some(Instant::now() + Duration::from_secs(30));
        let history = std::mem::take(&mut self.history);
        let replayed = !history.is_empty();
        for turn in history {
            if let Some(items) = turn["items"].as_array() {
                for item in items {
                    let mut driver = lock(driver)?;
                    events::item(&mut driver, item)?;
                    self.track(&mut driver, item, super::status::Seen::Replayed)?;
                }
            }
        }
        if replayed {
            self.status.end_replayed();
        }
        // Also carries the context use read from the rollout at launch.
        self.status.publish(&mut *lock(driver)?)?;
        // Client message IDs can be replayed in the resumed history. Keep
        // this launch's IDs distinct and within JSON's exact integer range.
        let mut id = u64::from(uuid::Uuid::new_v4().as_fields().0) * 1_000_000 + 2;
        let mut inflight: Option<(AgentAction, Instant)> = None;
        loop {
            let activity = lock(driver)?.activity();
            self.activity(activity);
            let wait = input_timeout(
                driver,
                &mut model_deadline,
                inflight.as_ref().map(|(_, until)| *until),
            )?;
            let input = match self.input.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                result => result?,
            };
            match input {
                Input::Command(command, turn, images) => {
                    ensure!(inflight.is_none(), "overlapping Codex controls");
                    if let Some(path) = self.unsubmitted.take() {
                        std::fs::remove_file(path).context("recording first Codex submission")?;
                    }
                    id += 1;
                    self.send(self.request(id, &command, turn.as_deref(), &images))?;
                    if let AgentAction::Send { text, .. } = &command {
                        show(
                            &mut *lock(driver)?,
                            &format!("deck-{id}"),
                            ItemKind::User,
                            text,
                        )?;
                    }
                    inflight = Some((command, Instant::now() + Duration::from_secs(30)));
                }
                Input::Answer(ticket, decision) => self.answer(ticket, decision)?,
                Input::Failure(reason) => bail!("{reason}"),
                Input::Record(value) => {
                    let mut driver = lock(driver)?;
                    if let Some(method) = value["method"].as_str() {
                        self.notification(&mut driver, method, value.get("id"), &value["params"])?;
                    } else if value["id"] == 0 && model_deadline.take().is_some() {
                        self.model_list(&mut driver, &value)?;
                    } else if value["id"] == id
                        && let Some((command, _)) = inflight.take()
                    {
                        if value.get("error").is_none()
                            && let Some(choice) = command.selection()
                        {
                            self.selected = choice.clone();
                        }
                        events::response(
                            &mut driver,
                            &value,
                            &command,
                            id,
                            self.completed.as_deref(),
                        )?;
                    }
                }
            }
        }
    }
}

// Discovery runs alongside controls. Its timeout must neither delay a
// control timeout nor disconnect a conversation that can still send.
fn input_timeout(
    driver: &Mutex<Driver>,
    model_deadline: &mut Option<Instant>,
    control_deadline: Option<Instant>,
) -> anyhow::Result<Duration> {
    let now = Instant::now();
    let wait = if let Some(until) = control_deadline {
        ensure!(now < until, "Codex control timed out, delivery unknown");
        until - now
    } else {
        Duration::from_secs(60)
    };
    if let Some(deadline) = *model_deadline {
        if now < deadline {
            return Ok(wait.min(deadline - now));
        }
        tracing::warn!("Codex model/list timed out");
        lock(driver)?.update_agent(|state| {
            state.model_error = Some("Codex timed out listing models".into());
        })?;
        *model_deadline = None;
    }
    Ok(wait)
}

fn models(result: &Value) -> Vec<Model> {
    let mut models = Vec::new();
    for item in result["data"].as_array().into_iter().flatten().take(100) {
        let Ok(name) = required(item, "model") else {
            continue;
        };
        if item["hidden"] == true || models.iter().any(|m: &Model| m.name == name) {
            continue;
        }
        let efforts: Vec<_> = item["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| required(option, "reasoningEffort").ok())
            .filter(|s| s.len() <= 32)
            .take(16)
            .map(str::to_owned)
            .collect();
        let default_effort = efforts
            .iter()
            .find(|effort| item["defaultReasoningEffort"] == effort.as_str())
            .or(efforts.first())
            .cloned();
        models.push(Model {
            name: name.into(),
            label: required(item, "displayName").unwrap_or(name).into(),
            efforts,
            default_effort,
        });
    }
    models
}
