//! One private app-server and one serialized RPC stream per native session.
mod events;
#[cfg(test)]
mod tests;
mod wire;

use super::{Adapter, Owner};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceInfo,
    control::Project,
    live::{CodexAction, Decision, Driver, Event, ItemKind, Launch, Model, Provider, Selection},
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

enum Input {
    Record(Value),
    Failure(String),
    Command(CodexAction, Option<String>),
    Answer(u64, Decision),
}

struct Codex {
    _process: wire::Child,
    send: SyncSender<Input>,
    worker: Option<Worker>,
    // Killing the group closes its pipes. Only then can the readers,
    // writer and event loop finish, before Owner releases the draft lock.
    threads: Threads,
}

#[derive(Default)]
struct Threads(Vec<std::thread::JoinHandle<()>>);

impl Drop for Threads {
    fn drop(&mut self) {
        let until = Instant::now() + Duration::from_secs(2);
        for thread in self.0.drain(..) {
            if let Err(error) = finish(thread, until) {
                tracing::error!(%error, "stopping Codex worker");
            }
        }
    }
}

fn finish<T>(thread: std::thread::JoinHandle<T>, until: Instant) -> anyhow::Result<T> {
    while !thread.is_finished() {
        ensure!(Instant::now() < until, "Codex worker did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("Codex worker stopped unexpectedly"))
}

pub(super) struct Startup {
    cancelled: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<anyhow::Result<Owner>>>,
}

impl Startup {
    pub(super) fn start(
        info: SurfaceInfo,
        project: Option<Project>,
        generation: String,
        sink: Arc<Mutex<super::super::Sink>>,
    ) -> anyhow::Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let thread = std::thread::Builder::new()
            .name("codex-connect".into())
            .spawn(move || {
                let result = open(&info, project.as_ref(), generation, sink, &stop);
                if let Err(error) = &result
                    && !stop.load(Ordering::Relaxed)
                {
                    tracing::error!("starting Codex: {error:#}");
                }
                result
            })?;
        Ok(Self {
            cancelled,
            thread: Some(thread),
        })
    }

    pub(super) fn poll(&mut self) -> Option<anyhow::Result<Owner>> {
        if !self.thread.as_ref()?.is_finished() {
            return None;
        }
        Some(finish(self.thread.take()?, Instant::now()).and_then(std::convert::identity))
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        // A tab can close while initialize is pending. Do not exit the
        // detached process while its worker still owns the child.
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && let Err(error) = finish(thread, Instant::now() + Duration::from_secs(4))
        {
            tracing::error!(%error, "stopping Codex startup");
        }
    }
}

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
}

fn open(
    info: &SurfaceInfo,
    project: Option<&Project>,
    generation: String,
    sink: Arc<Mutex<super::super::Sink>>,
    cancelled: &AtomicBool,
) -> anyhow::Result<Owner> {
    let host = paths::host_dir()?;
    let record = crate::state::load(&host)?
        .surfaces
        .into_iter()
        .find(|record| record.id == info.id && record.kind == info.kind)
        .context("session closed")?;
    let resume = record.agent_session;
    let parent = record
        .forked_from
        .as_deref()
        .map(|key| key.strip_prefix("codex:").context("invalid fork source"))
        .transpose()?;
    let mut threads = Threads::default();
    let (send, input) = mpsc::sync_channel(8);
    let (child, write) = wire::spawn(info, project, send.clone(), &mut threads)?;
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
    };
    // On startup failure kill the group before closing its input.
    let process = child;
    worker.rpc(
        cancelled,
        1,
        "initialize",
        &json!({
            "clientInfo":{"name":"deck","title":"Deck","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{}
        }),
    )?;
    worker.send(json!({"method":"initialized"}))?;
    let mut params = json!({"cwd":info.directory,"approvalPolicy":"never","sandbox":"danger-full-access","developerInstructions":crate::starter::INTRO});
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
                    generation: generation.clone(),
                },
                true,
            )
        })
        .transpose()?;
    let mut result = worker.rpc(cancelled, 2, method, &params)?;
    let id = required(&result["thread"], "id")?;
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == id
            && resume.as_deref().is_none_or(|saved| saved == id)
            && parent != Some(id),
        "unexpected Codex thread"
    );
    worker.thread = id.into();
    worker.selected = Selection {
        model: required(&result, "model")?.into(),
        effort: result["reasoningEffort"].as_str().map(str::to_owned),
    };
    let launch = Launch {
        provider: Provider::Codex,
        conversation: id.into(),
        generation,
    };
    if let Value::Array(turns) = result["thread"]["turns"].take() {
        worker.history = turns;
    }
    let mut owner = match owner {
        Some(owner) => owner,
        None => Owner::reserve(&host, launch, true)?,
    };
    if method == "thread/start" {
        let marker = super::super::pristine(&host, info.id);
        paths::write_atomically(&marker, worker.thread.as_bytes())?;
        worker.unsubmitted = Some(marker);
    }
    owner.start(Box::new(Codex {
        _process: process,
        send,
        worker: Some(worker),
        threads,
    }))?;
    Ok(owner)
}

fn required<'a>(value: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .with_context(|| format!("missing or invalid Codex {key}"))
}

fn lock(driver: &Mutex<Driver>) -> anyhow::Result<std::sync::MutexGuard<'_, Driver>> {
    driver
        .lock()
        .map_err(|_| anyhow::anyhow!("conversation driver stopped"))
}

impl Adapter for Codex {
    fn start(&mut self, driver: Arc<Mutex<Driver>>) -> anyhow::Result<()> {
        let mut worker = self.worker.take().context("already started")?;
        lock(&driver)?.update_codex(|state| state.selected = worker.selected.clone())?;
        let thread = std::thread::Builder::new()
            .name("codex-events".into())
            .spawn(move || {
                if let Err(error) = worker.run(&driver) {
                    tracing::warn!(%error,"Codex session disconnected");
                    worker.activity("idle");
                    if let Ok(mut driver) = lock(&driver) {
                        for ticket in worker.pending.keys() {
                            driver.cancel(*ticket);
                        }
                        if let Err(reason) = driver.update_codex(|state| {
                            state.failure = Some(events::short(&error.to_string()));
                            state.submitting = false;
                            state.turn = None;
                        }) {
                            tracing::error!(%reason,"recording Codex disconnect");
                        }
                    }
                }
            })?;
        self.threads.0.push(thread);
        Ok(())
    }
    fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()> {
        self.enqueue(Input::Answer(ticket, decision))
    }
    fn command(&self, command: CodexAction, turn: Option<String>) -> anyhow::Result<()> {
        self.enqueue(Input::Command(command, turn))
    }
}

impl Codex {
    fn enqueue(&self, input: Input) -> anyhow::Result<()> {
        self.send.try_send(input).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => {
                std::io::Error::new(std::io::ErrorKind::WouldBlock, "Codex busy, try again").into()
            }
            mpsc::TrySendError::Disconnected(_) => anyhow::anyhow!("Codex disconnected"),
        })
    }
}

impl Worker {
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

    fn rpc(
        &self,
        cancelled: &AtomicBool,
        id: u64,
        method: &str,
        params: &Value,
    ) -> anyhow::Result<Value> {
        self.send(json!({"id":id,"method":method,"params":params}))?;
        let until = Instant::now() + Duration::from_secs(30);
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

    fn request(&self, id: u64, command: &CodexAction, turn: Option<&str>) -> Value {
        let input = |text: &str| json!([{"type":"text","text":text,"text_elements":[]}]);
        let thread = &self.thread;
        let (method, params) = match command {
            CodexAction::Send { text, selection } => {
                let selected = selection.as_ref().unwrap_or(&self.selected);
                (
                    "turn/start",
                    json!({"threadId":thread,"clientUserMessageId":format!("deck-{id}"),"input":input(text),
                "model":selected.model,"effort":selected.effort}),
                )
            }
            CodexAction::Steer(text) => (
                "turn/steer",
                json!({"threadId":thread,"expectedTurnId":turn,"input":input(text)}),
            ),
            CodexAction::Stop => ("turn/interrupt", json!({"threadId":thread,"turnId":turn})),
            CodexAction::Inbox(_) => (
                "turn/start",
                json!({"threadId":thread,"input":input(deck_protocol::control::INBOX_NOTICE)}),
            ),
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
        driver.update_codex(|state| {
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

    fn run(&mut self, driver: &Mutex<Driver>) -> anyhow::Result<()> {
        self.send(json!({"id":0,"method":"model/list","params":{"limit":100}}))?;
        let mut model_deadline = Some(Instant::now() + Duration::from_secs(30));
        for turn in std::mem::take(&mut self.history) {
            if let Some(items) = turn["items"].as_array() {
                for item in items {
                    events::item(&mut *lock(driver)?, item)?;
                }
            }
        }
        // Client message IDs can be replayed in the resumed history. Keep
        // this launch's IDs distinct and within JSON's exact integer range.
        let mut id = u64::from(uuid::Uuid::new_v4().as_fields().0) * 1_000_000 + 2;
        let mut inflight: Option<(CodexAction, Instant)> = None;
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
                Input::Command(command, turn) => {
                    ensure!(inflight.is_none(), "overlapping Codex controls");
                    if let Some(path) = self.unsubmitted.take() {
                        std::fs::remove_file(path).context("recording first Codex submission")?;
                    }
                    id += 1;
                    self.send(self.request(id, &command, turn.as_deref()))?;
                    if let CodexAction::Send { text, .. } = &command {
                        events::show(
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
                            && let CodexAction::Send {
                                selection: Some(choice),
                                ..
                            } = &command
                        {
                            self.selected = choice.clone();
                        }
                        events::response(
                            &mut driver,
                            &value,
                            command,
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
        lock(driver)?.update_codex(|state| {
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
