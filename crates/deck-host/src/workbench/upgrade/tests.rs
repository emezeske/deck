use super::*;
use crate::{
    surface::{Notifier, Surface},
    tests::test_host,
};
use deck_protocol::{
    Grid, Key, SurfaceInfo, SurfaceKind,
    live::{Draft, Driver, Launch, Question, Status, Work},
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Releases by provider: installed, latest, and whether updating works.
struct Feed(Mutex<BTreeMap<&'static str, (String, String, bool)>>);
impl Vendor for Feed {
    fn installed(&self, provider: Provider) -> anyhow::Result<Option<String>> {
        Ok(lock(&self.0).get(name(provider)).map(|t| t.0.clone()))
    }
    fn latest(&self, provider: Provider) -> anyhow::Result<String> {
        Ok(lock(&self.0)[name(provider)].1.clone())
    }
    fn update(&self, provider: Provider) -> anyhow::Result<()> {
        let mut tools = lock(&self.0);
        let tool = tools.get_mut(name(provider)).unwrap();
        if tool.2 {
            tool.0.clone_from(&tool.1);
        }
        bail!("cleanup failed")
    }
}

fn feed(tools: &[(&'static str, &str, &str, bool)]) -> Feed {
    Feed(Mutex::new(
        tools
            .iter()
            .map(|t| (t.0, (t.1.into(), t.2.into(), t.3)))
            .collect(),
    ))
}

#[test]
fn the_installed_version_decides_whether_an_update_worked() {
    let folder = tempfile::tempdir().unwrap();
    let upgrade = Upgrade::with(
        folder.path(),
        Box::new(feed(&[
            ("claude", "2.1.1", "2.1.2", true),
            ("codex", "0.1.0", "0.2.0", false),
        ])),
    );
    upgrade.check();
    assert!(lock(&upgrade.state).tools.iter().all(Tool::outdated));
    upgrade.update();
    let tools = lock(&upgrade.state).tools.clone();
    // Both updaters reported an error, but one installed the release.
    assert_eq!(tools[0].installed.as_deref(), Some("2.1.2"));
    assert_eq!(tools[0].error, None);
    assert!(tools[1].outdated());
    assert_eq!(tools[1].error.as_deref(), Some("cleanup failed"));
}

#[test]
fn a_missing_cli_is_left_out_and_waiting_survives_a_reload() {
    let folder = tempfile::tempdir().unwrap();
    let load = || {
        Upgrade::with(
            folder.path(),
            Box::new(feed(&[("codex", "1.0", "1.0", true)])),
        )
    };
    let upgrade = load();
    upgrade.check();
    assert_eq!(lock(&upgrade.state).tools.len(), 1);
    assert_eq!(lock(&upgrade.state).stage(), Stage::Idle);
    upgrade.request(Request::Update).unwrap();
    assert_eq!(lock(&upgrade.state).stage(), Stage::Updating);
    let reloaded = load();
    assert_eq!(lock(&reloaded.state).stage(), Stage::Updating);
    reloaded.check();
    lock(&reloaded.state).update = false;
    reloaded.update();
    let reloaded = load();
    assert_eq!(lock(&reloaded.state).stage(), Stage::Restarting);
    reloaded.request(Request::Cancel).unwrap();
    assert_eq!(lock(&load().state).stage(), Stage::Idle);
}

#[test]
fn versions_and_casks_come_from_real_output_and_paths() {
    assert_eq!(
        version("2.1.354 (Claude Code)\n").as_deref(),
        Some("2.1.354")
    );
    assert_eq!(version("codex-cli 0.179.0").as_deref(), Some("0.179.0"));
    assert_eq!(version("not found"), None);
    let path = |text: &str| cask(Path::new(text));
    assert_eq!(
        path("/opt/homebrew/Caskroom/claude-code@latest/2.1.3/claude").as_deref(),
        Some("claude-code@latest")
    );
    assert_eq!(path("/home/a/.local/bin/codex"), None);
    assert_eq!(path("/opt/Caskroom/a b/1/x"), None);
}

/// An agent session whose conversation the test drives.
struct Agent {
    info: SurfaceInfo,
    driver: Arc<Mutex<Driver>>,
    closed: Arc<AtomicBool>,
}
impl Surface for Agent {
    fn info(&self) -> SurfaceInfo {
        self.info.clone()
    }
    fn snapshot(&self) -> Grid {
        Grid::blank(
            1,
            1,
            deck_protocol::palette::FOREGROUND,
            deck_protocol::palette::BACKGROUND,
        )
    }
    fn key(&self, _: &Key) -> anyhow::Result<()> {
        Ok(())
    }
    fn paste(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn resize(&self, _: u16, _: u16) -> anyhow::Result<()> {
        Ok(())
    }
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
    fn live(
        &self,
        _: String,
        request: Box<deck_protocol::live::Request>,
    ) -> anyhow::Result<Box<Page>> {
        lock(&self.driver)
            .transact(*request, |_| Ok(()), |_, _| Ok(()))
            .map(Box::new)
    }
}

struct Starter {
    folder: PathBuf,
    /// The version each launch reports.
    version: &'static str,
    driver: Arc<Mutex<Driver>>,
    closed: Arc<AtomicBool>,
    launches: Arc<AtomicU32>,
}
impl crate::starter::SurfaceStarter for Starter {
    fn start(
        &self,
        record: &SavedSurface,
        info: SurfaceInfo,
        _: Option<&str>,
        _: Notifier,
        _: Option<&deck_protocol::control::Checkout>,
    ) -> anyhow::Result<Arc<dyn Surface>> {
        let launch = self.launches.fetch_add(1, Ordering::AcqRel).to_string();
        let session = self.folder.join("sessions").join(record.id.0.to_string());
        std::fs::create_dir_all(&session)?;
        std::fs::write(session.join("generation"), &launch)?;
        save(
            &session.join("running.json"),
            &session::Running {
                generation: launch,
                source: session::SOURCE.map(str::to_owned),
                version: Some(self.version.into()),
            },
        )?;
        Ok(Arc::new(Agent {
            info,
            driver: self.driver.clone(),
            closed: self.closed.clone(),
        }))
    }
}

struct Fixture {
    folder: tempfile::TempDir,
    host: Host,
    id: SurfaceId,
    driver: Arc<Mutex<Driver>>,
    closed: Arc<AtomicBool>,
    launches: Arc<AtomicU32>,
}

fn fixture() -> Fixture {
    let folder = tempfile::tempdir().unwrap();
    let driver = Arc::new(Mutex::new(Driver::new(
        Launch {
            provider: Provider::Claude,
            conversation: "thread".into(),
            generation: "launch".into(),
        },
        Draft::default(),
        true,
    )));
    let (closed, launches) = (Arc::<AtomicBool>::default(), Arc::<AtomicU32>::default());
    let (mut host, _) = test_host(
        folder.path(),
        Starter {
            folder: folder.path().into(),
            version: "2.1.1",
            driver: driver.clone(),
            closed: closed.clone(),
            launches: launches.clone(),
        },
    );
    host.work.upgrade = Upgrade::with(
        folder.path(),
        Box::new(feed(&[("claude", "2.1.2", "2.1.2", true)])),
    );
    let id = host
        .open(&SurfaceKind::Claude, folder.path().display().to_string())
        .unwrap();
    lock(&host.work.activity).insert(id, "idle".into());
    Fixture {
        folder,
        host,
        id,
        driver,
        closed,
        launches,
    }
}

impl Fixture {
    /// One sweep, as if the session had already been idle long enough.
    fn sweep(&self) {
        let long_ago = Instant::now().checked_sub(SETTLE).unwrap();
        if let Ok(idle) = self.host.quiet_session(self.id).unwrap() {
            lock(&self.host.work.upgrade.state)
                .settling
                .insert(self.id, (idle, long_ago));
        }
        self.host.sweep().unwrap();
    }
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.host.work.upgrade.state)
    }
    fn activity(&self, state: &str) {
        lock(&self.host.work.activity).insert(self.id, state.into());
    }
    fn hold(&self) -> Option<Hold> {
        self.host.upgrade(Request::Read).unwrap().sessions[0]
            .hold
            .clone()
    }
}

#[test]
fn a_session_restarts_only_when_nothing_would_be_lost_and_only_once() {
    let test = fixture();
    let status = |running| Status {
        commands: vec![Work {
            id: "server".into(),
            title: "npm run dev".into(),
            running,
            started: None,
            finished: None,
        }],
        ..Status::default()
    };
    assert_eq!(test.host.outdated(false), []);
    test.host.work.upgrade.check();
    test.host.work.upgrade.request(Request::Update).unwrap();
    lock(&test.host.work.upgrade.state).update = false;

    // Each reason to wait, with the activity label lagging behind.
    lock(&test.driver)
        .update_agent(|state| state.turn = Some("turn".into()))
        .unwrap();
    test.sweep();
    assert_eq!(test.hold(), Some(Hold::Working));
    lock(&test.driver).update_agent(|s| s.turn = None).unwrap();
    let ticket = lock(&test.driver)
        .ask(Question::ClaudeInput {
            prompt: "Continue?".into(),
        })
        .unwrap();
    test.sweep();
    assert_eq!(test.hold(), Some(Hold::Question));
    lock(&test.driver).cancel(ticket);
    lock(&test.driver).status(status(true)).unwrap();
    // Push the status off the newest page.
    for _ in 0..40 {
        lock(&test.driver).update_agent(|_| {}).unwrap();
    }
    test.sweep();
    assert_eq!(test.hold(), Some(Hold::Background));
    assert_eq!(test.launches.load(Ordering::Acquire), 1);

    // Idle, but not for long enough yet.
    lock(&test.driver).status(status(false)).unwrap();
    test.host.sweep().unwrap();
    assert_eq!(test.hold(), None);
    assert!(!test.closed.load(Ordering::Acquire));

    test.sweep();
    assert!(test.closed.load(Ordering::Acquire));
    assert_eq!(test.launches.load(Ordering::Acquire), 2);
    assert_eq!(test.host.upgrade(Request::Read).unwrap().restarted, 1);

    // Nothing more happens until the new agent has connected.
    test.sweep();
    assert_eq!(test.state().starting, Some(test.id));
    assert!(test.state().restarting);

    // This stand-in reports the old version again. Trying once more would
    // restart it forever.
    test.activity("idle");
    test.sweep();
    test.sweep();
    assert_eq!(test.launches.load(Ordering::Acquire), 2);
    assert!(matches!(test.hold(), Some(Hold::Failed(_))));
    assert_eq!(test.host.upgrade(Request::Read).unwrap().stage, Stage::Idle);
}

#[test]
fn a_session_from_before_the_launch_record_is_left_to_a_person() {
    let test = fixture();
    let session = test
        .folder
        .path()
        .join("sessions")
        .join(test.id.0.to_string());
    std::fs::write(session.join("generation"), "another launch").unwrap();
    // Waiting for it to finish would promise a restart that never comes.
    test.activity("working");
    assert_eq!(test.hold(), Some(Hold::Unknown));
    test.activity("idle");
    assert_eq!(test.hold(), Some(Hold::Unknown));
    test.sweep();
    assert!(!test.closed.load(Ordering::Acquire));
}

#[test]
fn only_an_agent_that_never_started_is_listed_without_a_version() {
    let test = fixture();
    let session = test
        .folder
        .path()
        .join("sessions")
        .join(test.id.0.to_string());
    let generation = std::fs::read_to_string(session.join("generation")).unwrap();
    save(
        &session.join("running.json"),
        &session::Running {
            generation,
            source: None,
            version: None,
        },
    )
    .unwrap();
    assert_eq!(test.host.outdated(false), []);
    test.activity("failed");
    assert!(matches!(test.hold(), Some(Hold::Failed(_))));
}

#[test]
fn a_message_arriving_at_the_last_moment_keeps_the_session_running() {
    let test = fixture();
    test.host.work.upgrade.check();
    test.state().restarting = true;
    let idle = test.host.quiet_session(test.id).unwrap().unwrap();
    // The message is on its way to the agent, which has not taken it yet.
    let surface = test.host.surface(test.id).unwrap();
    let delivery = lock(&surface.deliveries);
    test.host.restart_quiet(test.id, idle);
    assert!(!test.closed.load(Ordering::Acquire));
    drop(delivery);
    // Now it has.
    lock(&test.driver)
        .update_agent(|state| state.submitting = true)
        .unwrap();
    test.host.restart_quiet(test.id, idle);
    assert!(!test.closed.load(Ordering::Acquire));
    assert!(test.state().attempted.is_empty());
    // Someone restarting a stuck agent does not wait for its message.
    let _stuck = lock(&surface.deliveries);
    test.host.restart_session(test.id, None).unwrap();
    assert!(test.closed.load(Ordering::Acquire));
}

#[test]
fn a_change_waits_while_a_restart_decides() {
    let test = fixture();
    let launch = lock(&test.driver)
        .transact(
            deck_protocol::live::Request {
                version: STATUS_VERSION,
                action: Action::Read { after: None },
            },
            |_| Ok(()),
            |_, _| Ok(()),
        )
        .unwrap()
        .launch;
    let save = deck_protocol::control::Command::Live {
        surface: test.id,
        request: Box::new(deck_protocol::live::Request {
            version: STATUS_VERSION,
            action: Action::Save {
                launch,
                draft: Draft {
                    text: "hello".into(),
                    ..Draft::default()
                },
            },
        }),
    };
    let surface = test.host.surface(test.id).unwrap();
    let restart = lock(&surface.deliveries);
    std::thread::scope(|scope| {
        let change = scope.spawn(|| test.host.command(None, save).unwrap());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(lock(&test.driver).draft().text, "");
        drop(restart);
        change.join().unwrap();
    });
    assert_eq!(lock(&test.driver).draft().text, "hello");
}

#[test]
fn activity_without_a_turn_and_a_cancel_both_keep_the_session_running() {
    let test = fixture();
    test.host.work.upgrade.check();
    test.state().restarting = true;
    let idle = test.host.quiet_session(test.id).unwrap().unwrap();
    // An older owner reports no turn for work its agent started itself.
    lock(&test.driver).update_agent(|_| {}).unwrap();
    test.host.restart_quiet(test.id, idle);
    assert!(!test.closed.load(Ordering::Acquire));
    let idle = test.host.quiet_session(test.id).unwrap().unwrap();
    test.host.work.upgrade.request(Request::Cancel).unwrap();
    test.host.restart_quiet(test.id, idle);
    assert!(!test.closed.load(Ordering::Acquire));
    assert!(test.state().attempted.is_empty());
}

#[test]
fn a_reload_reads_versions_before_deciding_nobody_is_waiting() {
    let mut test = fixture();
    lock(&test.driver)
        .update_agent(|state| state.turn = Some("turn".into()))
        .unwrap();
    let reload = || {
        Upgrade::with(
            test.folder.path(),
            Box::new(feed(&[("claude", "2.1.2", "2.1.2", true)])),
        )
    };
    let upgrade = reload();
    upgrade.request(Request::Update).unwrap();
    lock(&upgrade.state).update = false;
    upgrade.update();
    drop(upgrade);
    let upgrade = reload();
    assert!(!lock(&upgrade.state).update);
    test.host.work.upgrade = upgrade;
    test.host.upgrade_pass();
    assert!(test.state().restarting);
    assert_eq!(test.hold(), Some(Hold::Working));
}

#[test]
fn an_update_a_reload_interrupted_runs_again() {
    let mut test = fixture();
    let load = || {
        let feed = feed(&[("claude", "2.1.1", "2.1.2", true)]);
        Upgrade::with(test.folder.path(), Box::new(feed))
    };
    load().request(Request::Update).unwrap();
    test.host.work.upgrade = load();
    // Not while Deck itself is about to go away.
    test.host
        .shutdown(deck_protocol::control::Shutdown::Begin)
        .unwrap();
    assert!(!test.host.upgrade_pass());
    assert_eq!(test.state().stage(), Stage::Updating);
    assert!(test.state().tools[0].outdated());
    *lock(&test.host.work.shutdown) = None;
    assert!(test.host.upgrade_pass());
    assert!(!test.state().tools[0].outdated());
    assert!(!load().state.into_inner().unwrap().update);
}

#[test]
fn a_release_that_cannot_start_stops_at_the_first_session() {
    let test = fixture();
    let second = test
        .host
        .open(
            &SurfaceKind::Claude,
            test.folder.path().display().to_string(),
        )
        .unwrap();
    lock(&test.host.work.activity).insert(second, "idle".into());
    test.host.work.upgrade.check();
    test.state().restarting = true;
    let long_ago = Instant::now().checked_sub(SETTLE).unwrap();
    for id in [test.id, second] {
        let idle = test.host.quiet_session(id).unwrap().unwrap();
        test.state().settling.insert(id, (idle, long_ago));
    }
    test.host.sweep().unwrap();
    test.host.sweep().unwrap();
    assert_eq!(test.launches.load(Ordering::Acquire), 3);
    test.activity("failed");
    test.host.sweep().unwrap();
    assert_eq!(test.launches.load(Ordering::Acquire), 3);
    assert!(!test.state().restarting);
}

#[test]
fn a_failed_version_check_and_a_damaged_record_hide_nothing() {
    struct Broken;
    impl Vendor for Broken {
        fn installed(&self, _: Provider) -> anyhow::Result<Option<String>> {
            bail!("timed out")
        }
        fn latest(&self, _: Provider) -> anyhow::Result<String> {
            bail!("offline")
        }
        fn update(&self, _: Provider) -> anyhow::Result<()> {
            bail!("offline")
        }
    }
    let mut test = fixture();
    test.host.work.upgrade.check();
    test.host.work.upgrade.vendor = Box::new(Broken);
    test.host.work.upgrade.check();
    assert_eq!(test.host.outdated(false).len(), 1);
    assert!(test.state().tools[0].error.is_some());
    let session = test
        .folder
        .path()
        .join("sessions")
        .join(test.id.0.to_string());
    std::fs::write(session.join("running.json"), "{").unwrap();
    assert!(matches!(
        test.host.outdated(false)[0].hold,
        Some(Hold::Failed(_))
    ));
    // Nor can a damaged request keep the host from starting.
    let file = &test.host.work.upgrade.file;
    std::fs::write(file, "true").unwrap();
    let loaded = Upgrade::load(test.folder.path());
    assert_eq!(lock(&loaded.state).stage(), Stage::Idle);
}

#[test]
fn sessions_a_pending_update_would_restart_are_listed_but_never_swept() {
    let mut test = fixture();
    test.host.work.upgrade = Upgrade::with(
        test.folder.path(),
        Box::new(feed(&[("claude", "2.1.1", "2.1.2", true)])),
    );
    test.host.work.upgrade.check();
    assert_eq!(
        test.host.upgrade(Request::Read).unwrap().sessions[0].id,
        test.id
    );
    test.sweep();
    assert!(!test.closed.load(Ordering::Acquire));
}

#[test]
fn a_sub_agent_view_learns_whether_its_agent_still_works() {
    let test = fixture();
    let conversation = "11111111-2222-4333-8444-555555555555";
    for record in &mut test.host.lock_saved().surfaces {
        record.agent_session = Some(conversation.into());
    }
    let parent = format!("claude:{conversation}");
    let working = |agent: &str| test.host.subagent_working(&parent, agent);
    assert_eq!(working("review"), None);
    let status = |running| Status {
        subagents: vec![Work {
            id: "review".into(),
            title: "Deep review".into(),
            running,
            started: Some(crate::agents::now() - 60),
            finished: None,
        }],
        ..Status::default()
    };
    lock(&test.driver).status(status(true)).unwrap();
    // Push the status off the newest page.
    for _ in 0..40 {
        lock(&test.driver).update_agent(|_| {}).unwrap();
    }
    assert!(working("review").is_some_and(|seconds| (60..120).contains(&seconds)));
    assert_eq!(working("another"), None);
    assert_eq!(test.host.subagent_working("claude:closed", "review"), None);
    lock(&test.driver).status(status(false)).unwrap();
    assert_eq!(working("review"), None);
}

#[test]
fn the_overview_lists_an_agents_background_commands_without_its_own_turn() {
    let test = fixture();
    let titles = || {
        let overview = test.host.overview().unwrap();
        assert_eq!(overview.agents[0].session.id, test.id);
        let commands = overview.agents[0].commands.iter();
        commands.map(|work| work.title.clone()).collect::<Vec<_>>()
    };
    assert_eq!(titles(), [""; 0]);
    let work = |id: &str, title: &str| Work {
        id: id.into(),
        title: title.into(),
        running: true,
        started: Some(1),
        finished: None,
    };
    let status = Status {
        commands: vec![
            work(deck_protocol::live::OWN_TURN, "Continuing on its own"),
            work("task", "Run the test suite"),
            Work {
                running: false,
                finished: Some(now().saturating_sub(60)),
                ..work("build", "Built")
            },
            Work {
                running: false,
                finished: Some(now().saturating_sub(3600)),
                ..work("old", "Long gone")
            },
            // Replayed history does not say when.
            Work {
                running: false,
                ..work("replayed", "Before the restart")
            },
        ],
        ..Status::default()
    };
    lock(&test.driver).status(status).unwrap();
    assert_eq!(titles(), ["Run the test suite", "Built"]);
    assert_eq!(titles(), ["Run the test suite", "Built"]);
}

#[test]
fn an_agents_report_that_it_is_idle_reveals_what_it_waits_for() {
    let test = fixture();
    let session = || test.host.machine().sessions.remove(0);
    let launch = test.host.surface(test.id).unwrap().launch.clone();
    let thread = test.host.lock_saved().surfaces[0]
        .agent_session
        .clone()
        .unwrap();
    let report = |state: &str| {
        test.host
            .native_status(test.id, &launch, &thread, state.into())
            .unwrap();
    };
    let build = Work {
        id: "task".into(),
        title: "Build".into(),
        running: true,
        started: Some(1),
        finished: None,
    };
    report("working");
    lock(&test.driver)
        .status(Status {
            commands: vec![build],
            ..Status::default()
        })
        .unwrap();
    assert_eq!(session().awaits, None);
    // No viewer asks for the directory here.
    report("idle");
    let deadline = Instant::now() + Duration::from_secs(5);
    while session().awaits != Some(true) {
        assert!(Instant::now() < deadline, "its commands were never read");
        std::thread::sleep(Duration::from_millis(5));
    }

    // `deck wait` can itself be the background command.
    lock(&test.host.work.waiting).insert(test.id, 1);
    assert_eq!(session().state, "idle");
    report("working");
    assert_eq!(session().state, "waiting");
}

#[test]
fn a_stuck_agent_does_not_hold_up_the_overview() {
    let test = fixture();
    let commands = || test.host.overview().unwrap().agents[0].commands.clone();
    let status = Status {
        commands: vec![Work {
            id: "task".into(),
            title: "Run the test suite".into(),
            running: true,
            started: Some(1),
            finished: None,
        }],
        ..Status::default()
    };
    lock(&test.driver).status(status.clone()).unwrap();
    assert_eq!(commands(), status.commands);
    let stuck = lock(&test.driver);
    std::thread::scope(|scope| {
        let (sender, answers) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("overviews".into())
            .spawn_scoped(scope, move || {
                for _ in 0..2 {
                    sender.send(commands()).unwrap();
                }
            })
            .unwrap();
        // Clients give up on an overview after this long.
        let limit = deck_protocol::control::QUERY;
        let found = [answers.recv_timeout(limit), answers.recv_timeout(limit)];
        drop(stuck);
        // What it last reported still shows.
        assert_eq!(found, [Ok(status.commands.clone()), Ok(status.commands)]);
    });
}
