//! The private pipe and detached owner have the same lifetime for both providers.
use super::{Adapter, Owner, wire};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    SurfaceInfo,
    control::Project,
    live::{AgentAction, Decision, Driver, Event, ItemKind},
};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

pub(super) enum Input {
    Record(Value),
    Failure(String),
    Command(AgentAction, Option<String>, Vec<String>),
    Answer(u64, Decision),
}

pub(super) trait Backend: Send + 'static {
    fn run(&mut self, driver: &Mutex<Driver>) -> anyhow::Result<()>;
    fn disconnected(&self);

    fn serve(&mut self, driver: &Mutex<Driver>) {
        if let Err(error) = self.run(driver) {
            tracing::warn!(%error, "agent session disconnected");
            // Reject new commands before reporting failure to a potentially
            // stalled host. The worker still owns the command receiver.
            let result = lock(driver).and_then(|mut driver| {
                driver.cancel_all();
                if let Err(error) = driver.finish_submission(false) {
                    tracing::error!(%error, "recovering unconfirmed draft");
                }
                driver.update_agent(|state| {
                    state.failure = Some(short(&error.to_string()));
                    state.submitting = false;
                    state.turn = None;
                })
            });
            if let Err(reason) = result {
                tracing::error!(%reason, "recording agent disconnect");
            }
            self.disconnected();
        }
    }
}

pub(super) struct Runtime<T> {
    pub _process: wire::Child,
    pub send: SyncSender<Input>,
    pub worker: Option<T>,
    // Killing the group closes its pipes. Only then can the readers,
    // writer and event loop finish, before Owner releases the draft lock.
    pub threads: Threads,
}

#[derive(Default)]
pub(super) struct Threads(pub Vec<std::thread::JoinHandle<()>>);

impl Drop for Threads {
    fn drop(&mut self) {
        let until = Instant::now() + Duration::from_secs(2);
        for thread in self.0.drain(..) {
            if let Err(error) = finish(thread, until) {
                tracing::error!(%error, "stopping agent worker");
            }
        }
    }
}

fn finish<T>(thread: std::thread::JoinHandle<T>, until: Instant) -> anyhow::Result<T> {
    while !thread.is_finished() {
        ensure!(Instant::now() < until, "agent worker did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("agent worker stopped unexpectedly"))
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
            .name("agent-connect".into())
            .spawn(move || {
                let open = match info.kind {
                    deck_protocol::SurfaceKind::Claude => super::claude::open,
                    _ => super::codex::open,
                };
                let result = open(&info, project.as_ref(), &generation, sink.clone(), &stop);
                if let Err(error) = &result
                    && !stop.load(Ordering::Relaxed)
                {
                    tracing::error!("starting agent: {error:#}");
                    // Startup can fail before a thread exists. The live
                    // read returns the full diagnostic.
                    sink.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .activity("", "failed");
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
            tracing::error!(%error, "stopping agent startup");
        }
    }
}

pub(super) fn lock(driver: &Mutex<Driver>) -> anyhow::Result<std::sync::MutexGuard<'_, Driver>> {
    driver
        .lock()
        .map_err(|_| anyhow::anyhow!("conversation driver stopped"))
}

impl<T: Backend> Adapter for Runtime<T> {
    fn start(&mut self, driver: Arc<Mutex<Driver>>) -> anyhow::Result<()> {
        let mut worker = self.worker.take().context("already started")?;
        let thread = std::thread::Builder::new()
            .name("agent-events".into())
            .spawn(move || worker.serve(&driver))?;
        self.threads.0.push(thread);
        Ok(())
    }
    fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()> {
        self.enqueue(Input::Answer(ticket, decision))
    }
    fn command(
        &self,
        command: AgentAction,
        turn: Option<String>,
        images: Vec<String>,
    ) -> anyhow::Result<()> {
        self.enqueue(Input::Command(command, turn, images))
    }
}

impl<T> Runtime<T> {
    fn enqueue(&self, input: Input) -> anyhow::Result<()> {
        self.send.try_send(input).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => {
                std::io::Error::new(std::io::ErrorKind::WouldBlock, "agent busy, try again").into()
            }
            mpsc::TrySendError::Disconnected(_) => anyhow::anyhow!("agent disconnected"),
        })
    }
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
            Event::Item {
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

pub(super) fn string<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}

pub(super) fn notice(driver: &mut Driver, text: &str) -> anyhow::Result<()> {
    show(
        driver,
        &uuid::Uuid::new_v4().to_string(),
        ItemKind::Notice,
        &short(text),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{Action, Draft, Launch, Provider, Question, Request, VERSION};

    #[test]
    fn disconnect_retires_controls_before_reporting_failure() {
        struct Failed(Arc<Mutex<Driver>>, std::cell::Cell<bool>);
        impl Backend for Failed {
            fn run(&mut self, driver: &Mutex<Driver>) -> anyhow::Result<()> {
                let mut driver = lock(driver)?;
                driver.update_agent(|state| state.turn = Some("first".into()))?;
                driver.ask(Question::ClaudeInput {
                    prompt: "Continue?".into(),
                })?;
                anyhow::bail!("pipe closed")
            }
            fn disconnected(&self) {
                let mut driver = self.0.try_lock().unwrap();
                let page = driver
                    .transact(
                        Request {
                            version: VERSION,
                            action: Action::Read { after: None },
                        },
                        |_| panic!(),
                        |_, _| panic!(),
                    )
                    .unwrap();
                let state = page.state.unwrap();
                assert_eq!(state.pending, Vec::new());
                let agent = state.agent.unwrap();
                assert_eq!(agent.failure.as_deref(), Some("pipe closed"));
                assert!(agent.turn.is_none() && !agent.submitting);
                self.1.set(true);
            }
        }
        let launch = Launch {
            provider: Provider::Claude,
            conversation: "thread".into(),
            generation: "launch".into(),
        };
        let driver = Arc::new(Mutex::new(Driver::new(launch, Draft::default(), true)));
        let mut worker = Failed(driver.clone(), std::cell::Cell::new(false));
        worker.serve(&driver);
        assert!(worker.1.get());
        assert_eq!(lock(&driver).unwrap().activity(), "idle");
    }
}
