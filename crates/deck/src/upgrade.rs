//! `deck update-agents`: the same requests as the title bar's update window,
//! sent to one or every machine. Hosts do the work, so this can exit early.
use super::{C, Directory, Link, Reply, emit};
use anyhow::{bail, ensure};
use deck_protocol::{
    control::Machine,
    live::Provider,
    upgrade::{Hold, Report, Request, Stage},
};
use serde_json::json;
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

fn ask(directory: &Directory, machine: &Machine, request: Request) -> anyhow::Result<Report> {
    match Link::target(directory, &machine.key)?.call(C::Upgrade(request))? {
        Reply::Upgrade(report) => Ok(*report),
        _ => bail!("unexpected reply to an agent update"),
    }
}

/// Waits for the CLIs, never for busy sessions: those can take hours, and
/// one of them may be running this command.
fn finish(directory: &Directory, machine: &Machine, request: Request) -> anyhow::Result<Report> {
    let mut report = ask(directory, machine, request)?;
    let deadline = Instant::now() + Duration::from_secs(700);
    while matches!(report.stage, Stage::Checking | Stage::Updating) {
        ensure!(
            Instant::now() < deadline,
            "still updating, run deck update-agents --check later"
        );
        std::thread::sleep(Duration::from_millis(500));
        report = ask(directory, machine, Request::Read)?;
    }
    Ok(report)
}

fn describe(report: &Report) -> anyhow::Result<String> {
    let mut text = String::new();
    for tool in &report.tools {
        let name = match tool.provider {
            Provider::Claude => "Claude Code",
            Provider::Codex => "Codex",
        };
        write!(
            text,
            "\n  {name}  {}",
            tool.installed.as_deref().unwrap_or("unknown version")
        )?;
        if tool.outdated() {
            write!(text, "  {} available", tool.latest.as_deref().unwrap_or(""))?;
        }
        if let Some(error) = &tool.error {
            write!(text, "\n    {error}")?;
        }
    }
    for session in &report.sessions {
        let state = match &session.hold {
            None if report.stage == Stage::Restarting => "restarting",
            None => "can restart",
            Some(Hold::Working) => "working",
            Some(Hold::Question) => "waiting for an answer",
            Some(Hold::Background) => "running something in the background",
            Some(Hold::Unknown) => "restart it by hand, background commands unknown",
            Some(Hold::Failed(error)) => error,
        };
        write!(
            text,
            "\n  older session {}  {}  {state}",
            session.id.0, session.title
        )?;
    }
    Ok(text)
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    all_machines: bool,
    request: Request,
) -> anyhow::Result<u8> {
    let mut machines = vec![(&directory.local, true)];
    if all_machines {
        machines.extend(directory.peers.iter().map(|p| (&p.machine, p.online)));
    }
    let results: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = machines
            .into_iter()
            .map(|(machine, online)| {
                let work = move || {
                    ensure!(online, "offline");
                    finish(directory, machine, request)
                };
                let thread = std::thread::Builder::new()
                    .name("agent-update".into())
                    .spawn_scoped(scope, work);
                (machine, thread)
            })
            .collect();
        threads
            .into_iter()
            .map(|(machine, thread)| {
                let result = thread.map_err(anyhow::Error::from).and_then(|thread| {
                    thread
                        .join()
                        .map_err(|_| anyhow::anyhow!("worker failed"))?
                });
                (machine, result)
            })
            .collect()
    });
    let mut failed = false;
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for (machine, result) in results {
        match result {
            Ok(report) => {
                failed |= report.tools.iter().any(|tool| tool.error.is_some());
                lines.push(format!("{}{}", machine.name, describe(&report)?));
                rows.push(json!({"machine":machine.name,"key":machine.key,"report":report}));
            }
            Err(error) => {
                failed = true;
                lines.push(format!("{}  {error:#}", machine.name));
                rows.push(
                    json!({"machine":machine.name,"key":machine.key,"error":format!("{error:#}")}),
                );
            }
        }
    }
    emit(json, &rows, lines.join("\n"))?;
    Ok(u8::from(failed))
}
