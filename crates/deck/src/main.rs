//! Scriptable access to the same authenticated commands as Deck Home.
mod claude;
mod copy;
mod data;
mod diagnostics;
mod fleet;
mod patch;
mod quota;
mod resources;
mod setup;
mod update;
mod upgrade;
mod worktree;
use anyhow::{Context as _, bail, ensure};
use clap::{Parser, Subcommand};
use deck_protocol::{
    SurfaceId, SurfaceKind,
    control::{self, Command as C, Directory, Link, Message, Reply},
    paths::display_path,
};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    about = "Run jobs, manage sessions and exchange files and messages on paired Deck machines"
)]
struct Options {
    /// Print machine-readable results. For job exit 124, check the timeout field.
    #[arg(long, global = true)]
    json: bool,
    /// Project name or UUID. Defaults to this session or working directory.
    #[arg(long, global = true, env = "DECK_PROJECT")]
    project: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run a command under named machine locks without contacting the host.
    Lock(resources::Lock),
    /// Show local resource holders and waiters.
    Locks,
    /// Show the local checkout's assigned service ports.
    Ports,
    /// Stage origin/main on all paired hosts and restart together after all builds pass.
    Update {
        #[arg(long, conflicts_with = "online_only")]
        all_machines: bool,
        /// Exclude paired machines currently reported offline.
        #[arg(long)]
        online_only: bool,
        /// Verify the builds and discard them without restarting.
        #[arg(long)]
        stage_only: bool,
    },
    /// Update Claude Code and Codex, then restart older agent sessions as each becomes idle.
    UpdateAgents {
        #[arg(long)]
        all_machines: bool,
        /// Report new versions and older sessions without changing anything.
        #[arg(long, conflicts_with = "cancel")]
        check: bool,
        /// Stop restarting sessions that are still waiting.
        #[arg(long)]
        cancel: bool,
    },
    /// Install the finished build in an installer's folder and pair with its network.
    #[command(hide = true)]
    Setup { folder: PathBuf },
    /// List local crash reports, including worker panics and hangs.
    Crashes {
        #[arg(long, conflicts_with = "machine")]
        all_machines: bool,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Read a saved diagnostic report or just its stack.
    Crash {
        #[command(subcommand)]
        action: diagnostics::Report,
    },
    /// Read job output by machine/UUID or local UUID. Without a job, tail the client or host log.
    Logs {
        #[arg(conflicts_with_all = ["machine", "host", "previous"])]
        job: Option<String>,
        #[arg(long)]
        machine: Option<String>,
        #[arg(long)]
        host: bool,
        #[arg(long)]
        previous: bool,
    },
    /// Show this session, local machine and project.
    Status,
    /// Show how much of the Claude Code and Codex plan limits is used and when each resets.
    ///
    /// Reads the accounts signed in on this machine. A reading can be up to 10 minutes old.
    Quota {
        /// Show past readings, and which sessions on every machine used the most.
        ///
        /// A session's share is an estimate from its tokens, weighted by API prices. Use outside
        /// these machines is not counted. Columns show the last reading of each day.
        #[arg(long)]
        history: bool,
        /// How many past days the history covers.
        #[arg(long, default_value_t = 7, requires = "history",
            value_parser = clap::value_parser!(u8).range(1..=i64::from(deck_protocol::quota::MAX_DAYS)))]
        days: u8,
    },
    /// Restart an agent or terminal in its existing tab.
    RestartSession {
        #[arg(required_unless_present = "own", conflicts_with = "own")]
        target: Option<String>,
        #[arg(long = "self")]
        own: bool,
        #[arg(long = "continue", conflicts_with = "message")]
        resume_work: bool,
        #[arg(long)]
        message: Option<String>,
    },
    /// Confirm the current session is ready for this shutdown.
    ShutdownReady { ticket: String },
    /// Stop local Deck and its sessions. Keep saved tabs for next launch.
    Shutdown {
        #[arg(long, conflicts_with = "cancel")]
        force: bool,
        #[arg(long)]
        cancel: Option<String>,
    },
    /// Restart the host, preserving live terminals.
    Restart,
    /// List paired hosts, their keys and last known state.
    Machines,
    /// List local and paired sessions, optionally on just one machine.
    Sessions {
        #[arg(long)]
        machine: Option<String>,
    },
    /// Search local agent history or one paired machine. Use --project to narrow results.
    Search {
        #[arg(default_value = "")]
        text: String,
        #[arg(long, default_value = "local")]
        machine: String,
        #[arg(long)]
        tools: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Resume a machine/agent:uuid from search. Close any external instance first.
    Resume {
        conversation: String,
        /// Re-home a closed Codex conversation in this project on its owning machine.
        #[arg(long)]
        into_project: Option<String>,
    },
    /// Fork a machine/agent:uuid, optionally into a registered worktree.
    Fork {
        conversation: String,
        #[arg(long)]
        into_project: Option<String>,
    },
    /// Manage private checkouts and transfer committed work.
    #[command(subcommand)]
    Worktree(worktree::Action),
    /// Make and list folders for the files agents keep beside a project.
    #[command(subcommand)]
    Data(data::Action),
    /// Set the local parent directory for new projects.
    Source { directory: PathBuf },
    /// Show registered projects and machine-specific checkout paths.
    Projects,
    /// Register a trusted project locally and on the named peers. Opening it can run project commands.
    Register {
        name: String,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        clone: bool,
        #[arg(long = "on")]
        peers: Vec<String>,
    },
    /// Record a paired machine's address, verified by its full key on use.
    Bind {
        machine: String,
        address: std::net::SocketAddr,
    },
    /// Open a session in this project's checkout.
    Open {
        machine: String,
        #[arg(value_parser=["terminal","claude","codex","nvim","files","markdown","git","output"])]
        kind: String,
        /// Checkout-relative Markdown path.
        resource: Option<String>,
    },
    /// Read the visible text of machine/session.
    Screen { session: String },
    /// Paste text into a shell terminal. No implicit Enter.
    Write { session: String, text: String },
    /// Rename a tab without changing its session address.
    Rename { session: String, name: String },
    /// Close the tab on every client and discard saved output.
    Close { session: String },
    /// Inspect Git state, agent activity and jobs on registered machines.
    Checkouts,
    /// Execute a program without an implicit shell. Put arguments after --.
    Run {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        machine: Option<String>,
        /// Run concurrently in every registered checkout of this project.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        background: bool,
        /// In seconds. A service gets a day, the most a job can have.
        #[arg(
            long,
            default_value_t = 300,
            default_value_if("service", "true", "86400")
        )]
        timeout: u64,
        /// Mark a job meant to keep running, such as a dev server. Deck shows
        /// this session as waiting for its other jobs until they end.
        #[arg(long, requires = "background")]
        service: bool,
        /// What the job is for, in a few words, such as "Run the audio tests
        /// on the Mac". The Captain's job lists show it instead of the command.
        /// One line of up to 200 characters.
        #[arg(long)]
        description: Option<String>,
        #[arg(last = true, required = true)]
        arguments: Vec<String>,
    },
    /// Show background jobs on the selected machine and the session that
    /// started each.
    Jobs {
        #[arg(default_value = "local")]
        machine: String,
    },
    /// Show or set whether a machine's screen stays on while it is plugged in.
    ///
    /// It does by default, so that the machine does not lock and agents can use its windows. After
    /// 5 minutes without input Deck dims a built-in screen to 10%, and any input restores it.
    /// Windows and macOS only.
    KeepAwake {
        #[arg(default_value = "local")]
        machine: String,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
    /// Stop a job and its process group.
    Cancel { job: String },
    /// Wait for unread messages or a job. Expiry leaves a background job running.
    Wait {
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Save a named baseline of the local checkout without staging anything.
    Mark { name: String },
    /// Send a checked Git patch, inspect a saved patch or reverse a delivery.
    Patch(patch::Options),
    /// Sync working changes relative to the same Git commit.
    Sync {
        machine: String,
        #[arg(long)]
        dry_run: bool,
        /// Literal project-relative files and folders. Omit for the entire checkout.
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Copy a file or folder without overwriting. Use machine:path on one side.
    /// Paths start in the project, @downloads/ or @tmp/ on each machine.
    Copy {
        source: String,
        destination: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Send to machine/session, machine/owner (the Captain), #global, #project or #room/name.
    ///
    /// @everyone notifies open agents in #global, #PROJECT (including worktrees),
    /// #PROJECT/main or #PROJECT/TASK. Use it only when everyone needs to act.
    Send { to: String, text: String },
    /// Read DMs and room messages. Reading does not acknowledge them.
    Inbox {
        #[arg(long)]
        unread: bool,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Acknowledge one or more message IDs.
    Ack {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Receive notices for every message in a room.
    Subscribe {
        room: String,
        #[arg(long)]
        off: bool,
    },
    /// Report a session state to Deck Home.
    Activity {
        #[arg(value_parser=["working","idle","approval","online"])]
        state: String,
    },
    /// Claude Code hook entry point.
    #[command(hide = true)]
    Hook { state: String },
}

/// Every command's arguments and variables share the first few stack frames.
/// In a development build they exceed the 1 MiB that Windows gives a main
/// thread.
const STACK: usize = 16 << 20;

fn main() -> ExitCode {
    std::thread::Builder::new()
        .name("command".into())
        .stack_size(STACK)
        .spawn(run)
        .map_err(|error| error.to_string())
        // It printed its own panic message.
        .and_then(|command| command.join().map_err(|_| "the command failed".into()))
        .unwrap_or_else(|error| {
            // Fails either way, also if stderr is closed.
            drop(writeln!(std::io::stderr(), "deck: {error}"));
            ExitCode::FAILURE
        })
}

fn run() -> ExitCode {
    let options = Options::parse();
    let json = options.json;
    match execute(options) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let message = format!("{error:#}");
            let timeout = error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                .any(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    )
                });
            let code = if timeout { 124 } else { 1 };
            let result = if json {
                writeln!(
                    std::io::stdout(),
                    "{}",
                    json!({"error":message,"exit":code})
                )
            } else {
                writeln!(std::io::stderr(), "deck: {message}")
            };
            if result.is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::from(code)
        }
    }
}

fn emit(
    json: bool,
    data: &impl serde::Serialize,
    text: impl std::fmt::Display,
) -> anyhow::Result<()> {
    if json {
        writeln!(std::io::stdout(), "{}", serde_json::to_string(data)?)?;
    } else {
        writeln!(std::io::stdout(), "{text}")?;
    }
    Ok(())
}
fn session_id() -> anyhow::Result<Option<SurfaceId>> {
    std::env::var("DECK_SESSION_ID")
        .ok()
        .map(|value| Ok(SurfaceId(value.parse()?)))
        .transpose()
}
/// Recorded on jobs this command starts, so the session's tab can list
/// them on whichever machine they run.
fn job_origin() -> anyhow::Result<Option<deck_protocol::control::JobOrigin>> {
    Ok(session_id()
        .context("reading DECK_SESSION_ID")?
        .map(|session| deck_protocol::control::JobOrigin {
            machine: deck_protocol::paths::machine_name(),
            session,
        }))
}
fn project_id(directory: &Directory, selector: Option<&str>) -> anyhow::Result<String> {
    if let Some(name) = selector {
        return Ok(directory.project(name)?.id.clone());
    }
    let cwd = std::env::current_dir()?.canonicalize()?;
    Ok(directory
        .local
        .projects
        .iter()
        .find(|item| cwd.starts_with(&item.path))
        .context("specify --project or run inside a registered checkout")?
        .project
        .id
        .clone())
}
fn resume_checkout<'a>(
    directory: &'a Directory,
    machine: &str,
    key: &str,
    name: &str,
) -> anyhow::Result<&'a control::Checkout> {
    ensure!(
        key.starts_with("codex:"),
        "--into-project requires a Codex conversation"
    );
    let project = directory.project(name)?;
    directory
        .machine(machine)?
        .projects
        .iter()
        .find(|item| item.project.id == project.id)
        .with_context(|| format!("{name} has no checkout on {machine}"))
}

fn messages(json: bool, directory: &Directory, messages: &[Message]) -> anyhow::Result<()> {
    let text = messages
        .iter()
        .map(|m| {
            format!(
                "{}  {} -> {}  {}",
                m.id(),
                directory.label(&m.sender),
                directory.label(&m.to),
                m.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if json {
        let rows: Vec<_> = messages
            .iter()
            .map(|message| {
                let mut value = json!(message);
                value["id"] = json!(message.id());
                value["from"] = json!(directory.label(&message.sender));
                value["destination"] = json!(directory.label(&message.to));
                value
            })
            .collect();
        return emit(true, &rows, "");
    }
    emit(false, &messages, text)
}
fn execute(options: Options) -> anyhow::Result<u8> {
    let json = options.json;
    match options.action {
        Action::Lock(options) => return options.run(),
        Action::Locks => return resources::list(json),
        Action::Quota {
            history: true,
            days,
        } => return quota::history(json, days),
        Action::Quota { .. } => return quota::run(json),
        Action::Crashes {
            all_machines,
            machine,
        } => return diagnostics::list(json, all_machines, machine.as_deref()),
        Action::Crash { action } => return diagnostics::report(json, action),
        Action::Setup { folder } => return setup::run(&folder),
        Action::Logs {
            job: None,
            machine,
            host,
            previous,
        } => return diagnostics::logs(json, machine.as_deref(), host, previous),
        _ => {}
    }
    let session = session_id()?;
    if let Action::Hook { state } = &options.action {
        return claude::hook(session.context("no session")?, state);
    }
    let mut local = Link::local()?;
    let directory = local.directory()?;
    let project = || project_id(&directory, options.project.as_deref());
    let target = |machine: &str| Link::target(&directory, machine);
    let respond = |reply: Reply| -> anyhow::Result<()> {
        match reply {
            Reply::Text(text) => emit(json, &text, &text),
            Reply::Done => emit(json, &json!({"ok":true}), "OK"),
            Reply::Opened(id) => emit(json, &id, id.0),
            Reply::Messages(items) => messages(json, &directory, &items),
            _ => bail!("unexpected reply to Deck command"),
        }
    };
    match options.action {
        Action::Lock(_)
        | Action::Locks
        | Action::Quota { .. }
        | Action::Crashes { .. }
        | Action::Crash { .. }
        | Action::Setup { .. }
        | Action::Logs { job: None, .. } => {
            unreachable!("handled before connecting")
        }
        Action::Update {
            online_only,
            stage_only,
            ..
        } => {
            let revision = update::run(&directory, online_only, stage_only)?;
            emit(
                json,
                &json!({"revision":revision,"stage_only":stage_only}),
                &revision,
            )?;
        }
        Action::UpdateAgents {
            all_machines,
            check,
            cancel,
        } => {
            let request = if cancel {
                deck_protocol::upgrade::Request::Cancel
            } else if check {
                deck_protocol::upgrade::Request::Check
            } else {
                deck_protocol::upgrade::Request::Update
            };
            return upgrade::run(json, &directory, all_machines, request);
        }
        Action::RestartSession {
            target: name,
            own: _,
            resume_work,
            message,
        } => {
            let (machine, id) = if let Some(name) = name {
                let resolved = directory.resolve(&name)?;
                let (machine, id) = resolved
                    .split_once('/')
                    .context("expected machine/session")?;
                (machine.to_owned(), SurfaceId(id.parse()?))
            } else {
                (
                    directory.local.key.clone(),
                    session.context("--self requires a Deck session")?,
                )
            };
            let message = if resume_work {
                Some("Deck restarted this session at your request. Continue the previous task. Check repository state and running operations before resuming.".into())
            } else {
                message
            };
            respond(target(&machine)?.call(C::RestartSession { id, message })?)?;
        }
        Action::ShutdownReady { ticket } => {
            respond(local.call(C::Shutdown(control::Shutdown::Ready {
                session: session.context("expected Deck session")?,
                ticket,
            }))?)?;
        }
        Action::Restart => respond(local.call(C::Shutdown(control::Shutdown::RestartHost))?)?,
        Action::Shutdown { force, cancel } => {
            use control::Shutdown;
            if let Some(ticket) = cancel {
                respond(local.call(C::Shutdown(Shutdown::Cancel(ticket)))?)?;
                return Ok(0);
            }
            let Reply::Shutdown(mut status) = local.call(C::Shutdown(Shutdown::Begin))? else {
                bail!("missing shutdown status")
            };
            let start = Instant::now();
            if !force && !status.pending.is_empty() && !json {
                writeln!(
                    std::io::stderr().lock(),
                    "Waiting for {:?}. Cancel with deck shutdown --cancel {}",
                    status.pending,
                    status.ticket
                )?;
            }
            while !force && !status.pending.is_empty() {
                ensure!(
                    start.elapsed() < Duration::from_secs(59),
                    "Sessions still working: {:?}. Use deck shutdown --force to stop them.",
                    status.pending
                );
                std::thread::sleep(Duration::from_millis(350));
                let Reply::Shutdown(next) =
                    local.call(C::Shutdown(Shutdown::Poll(status.ticket)))?
                else {
                    bail!("missing shutdown status")
                };
                status = next;
            }
            respond(local.call(C::Shutdown(Shutdown::Stop {
                ticket: status.ticket,
                force,
            }))?)?;
        }
        Action::Status => {
            let current = if options.project.is_some() {
                Some(project()?)
            } else {
                project().ok()
            };
            let selected = current.as_ref().and_then(|id| {
                directory
                    .local
                    .projects
                    .iter()
                    .find(|p| p.project.id == *id)
            });
            let who = session.map_or_else(|| "owner".to_owned(), |id| id.0.to_string());
            let machine = &directory.local.name;
            let docs = deck_protocol::paths::state_dir()?.join("docs");
            emit(
                json,
                &json!({"machine":machine,"session":who,"project":selected,"docs":docs}),
                format!(
                    "{machine}/{who}  {}\nDocs  {}",
                    selected.map_or("No project", |p| &p.project.name),
                    display_path(&docs.to_string_lossy())
                ),
            )?;
        }
        Action::Search {
            text,
            machine,
            tools,
            offset,
        } => {
            use deck_protocol::archive::{Query, Request};
            let query = Query {
                project: options.project.as_ref().map(|_| project()).transpose()?,
                text,
                tools,
                offset,
                ..Query::default()
            };
            let Reply::Search(page) = target(&machine)?.call(C::Archive(Request::Search(query)))?
            else {
                bail!("expected search results")
            };
            let mut lines = Vec::new();
            for row in &page.rows {
                let label = format!("{}  {}", row.title, row.excerpt)
                    .replace(['\u{1}', '\u{2}'], "")
                    .replace(char::is_control, " ");
                lines.push(format!("{machine}/{}  {}", row.key, label.trim()));
            }
            if page.more {
                lines.push(format!(
                    "Next page with --offset {}",
                    offset.saturating_add(page.rows.len())
                ));
            }
            if page.indexing || page.errors > 0 {
                lines.push(format!(
                    "Indexing {}  Import errors {}",
                    page.indexing, page.errors
                ));
            }
            emit(json, &page, lines.join("\n"))?;
        }
        Action::Resume {
            ref conversation, ..
        }
        | Action::Fork {
            ref conversation, ..
        } => {
            use deck_protocol::archive::Request;
            let (machine, key) = conversation
                .split_once('/')
                .context("expected machine/agent:uuid")?;
            // DECK_PROJECT describes the caller. Only an explicit destination
            // may replace the conversation's saved working directory.
            let checkout = match &options.action {
                Action::Fork {
                    into_project: Some(name),
                    ..
                } => {
                    let id = &directory.project(name)?.id;
                    Some(
                        directory
                            .machine(machine)?
                            .projects
                            .iter()
                            .find(|item| item.project.id == *id)
                            .context("destination is not on the agent's machine")?,
                    )
                }
                Action::Resume {
                    into_project: Some(name),
                    ..
                } => Some(resume_checkout(&directory, machine, key, name)?),
                _ => None,
            };
            let mut link = target(machine)?;
            let reply = link.call(C::Archive(Request::Launch {
                key: key.to_owned(),
                directory: checkout.map(|item| item.path.clone()),
                fork: matches!(options.action, Action::Fork { .. }),
            }))?;
            if let Some(item) = checkout
                && !matches!(options.action, Action::Fork { .. })
            {
                // Launch can return an already open tab without moving it.
                let Reply::Conversation(view) = link.call(C::Archive(Request::Read {
                    key: key.to_owned(),
                    from: 0,
                    backwards: true,
                    tools: false,
                }))?
                else {
                    bail!("could not confirm the resumed conversation's project")
                };
                ensure!(
                    view.summary.directory == item.path
                        && view.summary.project.as_ref() == Some(&item.project.id),
                    "conversation did not move; close its Deck tab before resuming into another project"
                );
            }
            respond(reply)?;
        }
        Action::Machines | Action::Projects | Action::Sessions { .. } => {
            let selected = match &options.action {
                Action::Sessions {
                    machine: Some(name),
                } => Some(&directory.machine(name)?.key),
                _ => None,
            };
            let mut data: Vec<Value> = Vec::new();
            let mut lines = Vec::new();
            for (machine, online, seen, address) in
                std::iter::once((&directory.local, true, None, None)).chain(
                    directory
                        .peers
                        .iter()
                        .map(|p| (&p.machine, p.online, p.seen, p.address)),
                )
            {
                if selected.is_some_and(|key| key != &machine.key) {
                    continue;
                }
                let name = &machine.name;
                let state = if online { "online" } else { "offline" };
                match &options.action {
                    Action::Sessions { .. } => {
                        for s in &machine.sessions {
                            data.push(json!({"machine":name,"online":online,"session":s}));
                            lines.push(format!(
                                "{name}/{}  {:?}  {}  {}  {}",
                                s.id.0,
                                s.icon,
                                if online { &s.state } else { state },
                                s.title,
                                display_path(&s.directory)
                            ));
                        }
                    }
                    Action::Projects => {
                        for item in &machine.projects {
                            data.push(json!({"machine":name,"checkout":item}));
                            lines.push(format!(
                                "{}  {}  {name}  {}",
                                item.project.name,
                                item.project.id,
                                display_path(&item.path)
                            ));
                        }
                    }
                    _ => {
                        data.push(json!({"machine":name,"online":online,"source":machine.source,"key":machine.key,"seen":seen,"address":address}));
                        lines.push(format!(
                            "{name}  {state}  {}  {}",
                            machine.key,
                            machine
                                .source
                                .as_deref()
                                .map_or_else(|| "source not set".into(), display_path)
                        ));
                    }
                }
            }
            emit(json, &data, lines.join("\n"))?;
        }
        Action::Source { directory: path } => respond(local.call(C::SetSource(
            std::path::absolute(path)?.display().to_string(),
        ))?)?,
        Action::Bind { machine, address } => respond(local.call(C::Bind {
            key: directory.machine(&machine)?.key.clone(),
            address,
        })?)?,
        Action::Register {
            name,
            path,
            remote,
            clone,
            peers,
        } => {
            let path = path
                .map(std::path::absolute)
                .transpose()?
                .map(|p| p.display().to_string());
            let results = local.register(&directory, name, path, remote, clone, &peers)?;
            emit(
                json,
                &results,
                results
                    .iter()
                    .map(|p| {
                        format!(
                            "{}  {}  {}",
                            p.project.name,
                            p.project.id,
                            display_path(&p.path)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )?;
        }
        Action::Open {
            machine,
            kind,
            resource,
        } => {
            ensure!(
                resource.is_some() == (kind == "markdown"),
                "supply a path for markdown only"
            );
            let kind = if kind == "markdown" {
                SurfaceKind::Markdown {
                    path: resource.context("missing Markdown path")?,
                }
            } else if kind == "output" {
                SurfaceKind::Output
            } else if kind == "git" {
                SurfaceKind::Git { module: None }
            } else if kind == "files" {
                SurfaceKind::Files
            } else if kind == "nvim" {
                SurfaceKind::Neovim
            } else if kind == "claude" {
                SurfaceKind::Claude
            } else if kind == "codex" {
                SurfaceKind::Codex
            } else {
                SurfaceKind::Terminal {
                    program: (kind != "terminal").then_some(kind),
                    arguments: vec![],
                }
            };
            respond(target(&machine)?.call(C::Open {
                project: project()?,
                kind,
            })?)?;
        }
        Action::Screen { ref session }
        | Action::Close { ref session }
        | Action::Write { ref session, .. }
        | Action::Rename { ref session, .. } => {
            let resolved = directory.resolve(session)?;
            let (key, id) = resolved
                .split_once('/')
                .context("expected machine/session")?;
            let id = SurfaceId(id.parse()?);
            let command = match options.action {
                Action::Screen { .. } => C::Screen(id),
                Action::Close { .. } => C::Close(id),
                Action::Write { text, .. } => C::Write(id, text),
                Action::Rename { name, .. } => C::Rename(id, name),
                _ => bail!("expected session action"),
            };
            respond(target(key)?.call(command)?)?;
        }
        Action::Ports => {
            let Reply::Text(text) =
                local.worktree(&project()?, deck_protocol::worktree::Request::Ports)?
            else {
                bail!("expected service ports")
            };
            let ports: std::collections::BTreeMap<String, u16> = serde_json::from_str(&text)?;
            emit(
                json,
                &ports,
                ports
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )?;
        }
        Action::Worktree(action) => {
            worktree::run(json, &directory, options.project.as_deref(), action)?;
        }
        Action::Data(action) => {
            return data::run(json, &directory, options.project.as_deref(), action);
        }
        Action::Checkouts => return fleet::checkouts(json, &directory, &project()?),
        Action::Run {
            all: true,
            background,
            timeout,
            service,
            description,
            arguments,
            ..
        } => {
            let project = project()?;
            let command = C::Run {
                project: project.clone(),
                arguments,
                seconds: timeout,
                origin: job_origin()?,
                description,
                service,
            };
            return fleet::run(json, &directory, &project, background, timeout, &command);
        }
        Action::Run {
            machine,
            all: false,
            background,
            timeout,
            service,
            description,
            arguments,
        } => {
            let machine = machine.context("specify a machine or --all")?;
            let mut link = target(&machine)?;
            let Reply::Job(job) = link.call(C::Run {
                project: project()?,
                arguments,
                seconds: timeout,
                origin: job_origin()?,
                description,
                service,
            })?
            else {
                bail!("expected job")
            };
            if background {
                emit(json, &job, format!("{machine}/{}", job.id))?;
            } else {
                return follow(
                    json,
                    &mut link,
                    || target(&machine),
                    &job.id,
                    Some(timeout.saturating_add(5)),
                );
            }
        }
        Action::KeepAwake { machine, on, off } => {
            let change = (on || off).then_some(on);
            let Reply::KeepAwake(enabled) = target(&machine)?.call(C::KeepAwake(change))? else {
                bail!("expected the screen setting")
            };
            emit(
                json,
                &json!({ "keep_awake": enabled }),
                if enabled { "on" } else { "off" },
            )?;
        }
        Action::Jobs { machine } => {
            let Reply::Jobs(jobs) = target(&machine)?.call(C::Jobs)? else {
                bail!("expected jobs")
            };
            emit(
                json,
                &jobs,
                jobs.iter()
                    .map(|j| {
                        let started_by = j.origin.as_ref().map_or_else(String::new, |origin| {
                            format!("  from {}/{}", origin.machine, origin.session.0)
                        });
                        format!("{machine}/{}  {}  {}{started_by}", j.id, j.state, j.title())
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )?;
        }
        Action::Logs {
            job: Some(ref job), ..
        }
        | Action::Cancel { ref job }
        | Action::Wait {
            job: Some(ref job), ..
        } => {
            let (machine, id) = job.split_once('/').unwrap_or(("local", job));
            let mut link = target(machine)?;
            match options.action {
                Action::Cancel { .. } => respond(link.call(C::Cancel(id.to_owned()))?)?,
                Action::Wait { timeout, .. } => {
                    return follow(json, &mut link, || target(machine), id, Some(timeout));
                }
                _ => return follow(json, &mut link, || target(machine), id, None),
            }
        }
        Action::Mark { name } => {
            let Reply::Text(text) = local.call(C::Patch {
                project: project()?,
                request: deck_protocol::patch::Request::Mark { name: name.clone() },
            })?
            else {
                bail!("expected mark")
            };
            emit(
                json,
                &json!({"mark":name,"head":text}),
                format!("Marked {name} at {text}"),
            )?;
        }
        Action::Patch(options) => patch::run(json, &directory, &project()?, options)?,
        Action::Sync {
            machine,
            dry_run,
            paths,
        } => {
            sync(
                json,
                &directory,
                &project()?,
                &machine,
                dry_run,
                &scope(&paths),
            )?;
        }
        Action::Copy {
            source,
            destination,
            dry_run,
        } => {
            copy::run(json, &directory, project, &source, &destination, dry_run)?;
        }
        Action::Send { to, text } => respond(local.call(C::Send { session, to, text })?)?,
        Action::Inbox { unread, all, after } => respond(local.call(C::Inbox {
            session,
            unread,
            all,
            after,
        })?)?,
        Action::Ack { ids } => respond(local.call(C::Acknowledge { session, ids })?)?,
        Action::Subscribe { room, off } => respond(local.call(C::Subscribe {
            session,
            room,
            enabled: !off,
        })?)?,
        Action::Activity { state } => respond(local.call(C::Activity {
            session: session.context("no session")?,
            state,
        })?)?,
        Action::Wait { timeout, job: None } => {
            let until = deadline(timeout)?;
            loop {
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    emit(json, &json!({"timeout":true}), "Timed out")?;
                    return Ok(124);
                }
                let milliseconds = u64::try_from(remaining.as_millis().clamp(1, 5000))?;
                let Reply::Messages(items) = local.call(C::Await {
                    session,
                    milliseconds,
                })?
                else {
                    bail!("expected messages")
                };
                if !items.is_empty() {
                    messages(json, &directory, &items)?;
                    if let Some(session) = session
                        && directory.local.sessions.iter().any(|s| {
                            s.id == session && s.icon == deck_protocol::SurfaceIcon::ClaudeCode
                        })
                    {
                        local.call(C::ClaimClaudeNotice {
                            session,
                            displayed: Some(items.iter().map(Message::id).collect()),
                        })?;
                    }
                    return Ok(0);
                }
            }
        }
        Action::Hook { .. } => bail!("expected a hook session"),
    }
    Ok(0)
}
fn deadline(seconds: u64) -> anyhow::Result<Instant> {
    ensure!((1..=86405).contains(&seconds), "timeout out of range");
    Ok(Instant::now() + Duration::from_secs(seconds))
}
fn job_result(state: &str, exit: Option<i32>, expired: bool, waiting: bool) -> (u8, bool) {
    if expired || state == "timeout" {
        return (124, true);
    }
    if !waiting {
        return (0, false);
    }
    // A process can itself exit with 124 before either deadline expires.
    (
        exit.and_then(|code| u8::try_from(code).ok()).unwrap_or(1),
        false,
    )
}
fn follow(
    json: bool,
    link: &mut Link,
    reconnect: impl Fn() -> anyhow::Result<Link>,
    id: &str,
    timeout: Option<u64>,
) -> anyhow::Result<u8> {
    let mut output = Vec::<u8>::new();
    let (job, expired) = monitor(link, reconnect, id, timeout, |bytes| {
        if json {
            ensure!(
                output.len() + bytes.len() <= 32 * 1024 * 1024,
                "JSON output exceeds 32 MiB, use deck logs without --json"
            );
            output.extend_from_slice(bytes);
        } else {
            std::io::stdout().write_all(bytes)?;
        }

        Ok(())
    })?;
    let (code, timed_out) = job_result(&job.state, job.exit, expired, timeout.is_some());
    if json {
        emit(
            true,
            &json!({"job":job,"output":String::from_utf8_lossy(&output),"timeout":timed_out}),
            "",
        )?;
    } else if timed_out {
        writeln!(std::io::stderr(), "timed out, job {id} is {}", job.state)?;
    }
    Ok(code)
}

fn monitor(
    link: &mut Link,
    reconnect: impl Fn() -> anyhow::Result<Link>,
    id: &str,
    timeout: Option<u64>,
    mut receive: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<(control::Job, bool)> {
    let until = deadline(timeout.unwrap_or(60))?;
    let mut offset = 0;
    loop {
        let read = |link: &mut Link| {
            link.call(C::Log {
                job: id.to_owned(),
                offset,
            })
        };
        let result = read(link).or_else(|error| {
            if !link.incomplete() || timeout.is_none() {
                return Err(error);
            }
            // Never replay Run. A replacement host serves the same immutable log prefix.
            let limit = until.min(Instant::now() + Duration::from_secs(60));
            let mut failure = error;
            while Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(250));
                match reconnect() {
                    Ok(next) => {
                        *link = next;
                        match read(link) {
                            Err(error) if link.incomplete() => failure = error,
                            other => return other,
                        }
                    }
                    Err(error) => failure = error,
                }
            }
            Err(failure)
        });
        let Reply::Log { job, bytes, more } = result.with_context(|| {
            format!("checking job {id} at byte {offset}, inspect with deck jobs before retrying")
        })?
        else {
            bail!("expected log")
        };
        offset += bytes.len() as u64;
        receive(&bytes)?;
        let expired = Instant::now() >= until;
        if (!more && (job.state != "running" || timeout.is_none())) || expired {
            return Ok((job, expired));
        }
        if !more {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}
fn copy_path(path: &str) -> (Option<&'static str>, &str) {
    for (prefix, root) in [
        ("@tmp/", control::TEMP),
        ("/tmp/", control::TEMP),
        ("@downloads/", control::DOWNLOADS),
        ("~/Downloads/", control::DOWNLOADS),
    ] {
        if let Some(relative) = path.strip_prefix(prefix) {
            return (Some(root), relative);
        }
    }
    (None, path)
}

fn scope(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.replace('\\', "/")
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_owned()
        })
        .collect()
}

fn sync(
    json: bool,
    directory: &Directory,
    project: &str,
    to: &str,
    dry_run: bool,
    scope: &[String],
) -> anyhow::Result<()> {
    ensure!(
        directory.local.key != directory.machine(to)?.key,
        "choose a different destination machine"
    );
    let mut source = Link::local()?;
    let mut destination = Link::target(directory, to)?;
    let Reply::Manifest(manifest) = source.call(C::Export {
        project: project.to_owned(),
        path: None,
        scope: scope.to_vec(),
    })?
    else {
        bail!("expected a file manifest")
    };
    let revision = manifest.revision.clone().context("missing sync revision")?;
    let Reply::Manifest(plan) = destination.call(C::Plan(manifest))? else {
        bail!("expected a transfer plan")
    };
    ensure!(
        plan.scope == scope
            && plan.revision.as_ref() == Some(&revision)
            && plan.project.id == project,
        "destination changed sync scope"
    );
    let lines = plan
        .changes
        .iter()
        .map(|c| {
            format!(
                "{} {}",
                if c.digest.is_none() {
                    "delete"
                } else {
                    "write"
                },
                c.path
            )
        })
        .collect::<Vec<_>>();
    if !dry_run && !plan.changes.is_empty() {
        source.send_changes(&mut destination, &plan)?;
    }
    emit(
        json,
        &json!({"changes":lines,"dry_run":dry_run}),
        if lines.is_empty() {
            "No changes".into()
        } else {
            lines.join("\n")
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resume_uses_the_owning_machines_checkout() {
        let checkout = control::Checkout {
            project: control::Project {
                id: "id".into(),
                name: "deck".into(),
                remote: None,
                worktree: "main".into(),
            },
            path: "/local/deck".into(),
        };
        let mut directory = Directory {
            local: control::Machine {
                projects: vec![checkout.clone()],
                ..Default::default()
            },
            peers: vec![control::Peer {
                machine: control::Machine {
                    name: "remote".into(),
                    ..Default::default()
                },
                address: None,
                online: true,
                seen: None,
            }],
        };
        assert!(resume_checkout(&directory, "remote", "codex:thread", "deck").is_err());
        directory.peers[0].machine.projects.push(control::Checkout {
            path: "/remote/deck".into(),
            ..checkout
        });
        assert_eq!(
            resume_checkout(&directory, "remote", "codex:thread", "deck")
                .unwrap()
                .path,
            "/remote/deck"
        );
        assert!(resume_checkout(&directory, "local", "claude:thread", "deck").is_err());
    }
    #[test]
    fn copy_roots_are_explicit_on_each_endpoint() {
        assert_eq!(copy_path("@downloads/a"), (Some(control::DOWNLOADS), "a"));
        assert_eq!(copy_path("/tmp/a"), (Some(control::TEMP), "a"));
        assert_eq!(copy_path("@tmp/a"), (Some(control::TEMP), "a"));
        assert_eq!(copy_path("tmp/a"), (None, "tmp/a"));
        assert_eq!(copy_path("/tmp2/a"), (None, "/tmp2/a"));
    }

    #[test]
    fn a_program_exit_code_is_not_a_deck_timeout() {
        assert_eq!(job_result("failed", Some(124), false, true), (124, false));
        assert_eq!(job_result("failed", Some(124), false, false), (0, false));
        assert_eq!(job_result("timeout", None, false, true), (124, true));
        assert_eq!(job_result("running", None, true, true), (124, true));
    }

    #[test]
    fn defaults_are_finite_and_remote_arguments_are_literal() {
        assert!(Options::try_parse_from(["deck", "run", "--", "test"]).is_err());
        assert!(Options::try_parse_from(["deck", "run", "mac", "--all", "--", "test"]).is_err());
        assert!(
            matches!(Options::try_parse_from(["deck","run","--all","--","echo","--all"]).unwrap().action,Action::Run{all:true,machine:None,arguments,..} if arguments==["echo","--all"])
        );
        let opts = Options::try_parse_from([
            "deck",
            "run",
            "mac",
            "--description",
            "Read the history",
            "--",
            "git",
            "log",
            "--oneline",
            "a b",
            "*",
        ])
        .unwrap();
        let Action::Run {
            arguments,
            timeout,
            description,
            ..
        } = opts.action
        else {
            panic!("expected run")
        };
        assert_eq!(arguments, ["git", "log", "--oneline", "a b", "*"]);
        assert_eq!(timeout, 300);
        assert_eq!(description.as_deref(), Some("Read the history"));
        let serve = |options: &[&str]| {
            let arguments = [
                &["deck", "run", "mac", "--service"],
                options,
                &["--", "serve"],
            ];
            Options::try_parse_from(arguments.concat()).map(|options| options.action)
        };
        assert!(serve(&[]).is_err());
        for (options, seconds) in [
            (&["--background"][..], 86400),
            (&["--background", "--timeout", "60"], 60),
        ] {
            assert!(matches!(
                serve(options),
                Ok(Action::Run { service: true, timeout, .. }) if timeout == seconds
            ));
        }
        let wait = Options::try_parse_from(["deck", "wait"]).unwrap();
        assert!(matches!(wait.action, Action::Wait { timeout: 60, .. }));
        assert!(deadline(u64::MAX).is_err());
        assert!(deadline(0).is_err());
    }
}
