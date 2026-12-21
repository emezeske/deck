//! Fan out independent requests to known checkouts. A failed result must
//! never hide a sibling's job ID or cause its command to be resubmitted.
use super::{C, Directory, Link, Reply, control, emit, monitor};
use anyhow::{Context as _, bail, ensure};
use serde_json::{Value, json};
use std::fmt::Write as _;

struct Report {
    data: Value,
    text: String,
    success: bool,
}

fn each(
    json: bool,
    directory: &Directory,
    project: &str,
    request: impl Fn(&control::Machine, &control::Checkout) -> anyhow::Result<Report> + Sync,
) -> anyhow::Result<u8> {
    let targets: Vec<_> = std::iter::once(&directory.local)
        .chain(directory.peers.iter().map(|p| &p.machine))
        .filter_map(|machine| {
            Some((
                machine,
                machine.projects.iter().find(|c| c.project.id == project)?,
            ))
        })
        .collect();
    ensure!(!targets.is_empty(), "no registered checkouts");
    ensure!(targets.len() <= 64, "too many checkout targets");
    let mut reports = Vec::new();
    let mut lines = Vec::new();
    let mut failed = false;
    std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(machine, item)| {
                let action = &request;
                (
                    machine,
                    std::thread::Builder::new()
                        .name("checkout".into())
                        .spawn_scoped(scope, move || action(machine, item)),
                )
            })
            .collect();
        for (machine, handle) in handles {
            let result = handle
                .map_err(anyhow::Error::from)
                .and_then(|task| task.join().map_err(|_| anyhow::anyhow!("worker failed"))?);
            let mut report = result.unwrap_or_else(|error| Report {
                data: json!({"error":format!("{error:#}")}),
                text: format!("{error:#}"),
                success: false,
            });
            report.data["machine"] = json!(machine.name);
            report.data["key"] = json!(machine.key);
            report.data["ok"] = json!(report.success);
            failed |= !report.success;
            lines.push(format!("{}  {}", machine.name, report.text));
            reports.push(report.data);
        }
    });
    emit(json, &reports, lines.join("\n"))?;
    Ok(u8::from(failed))
}

pub(super) fn checkouts(json: bool, directory: &Directory, project: &str) -> anyhow::Result<u8> {
    each(json, directory, project, |machine, item| {
        let mut link = Link::target(directory, &machine.key)?;
        let Reply::Machine(current) = link.call(C::Machine)? else {
            bail!("expected machine")
        };
        let checkout = current
            .projects
            .iter()
            .find(|c| c.project.id == project)
            .context("checkout no longer registered")?;
        let Reply::Jobs(jobs) = link.call(C::Jobs)? else {
            bail!("expected jobs")
        };
        let jobs: Vec<_> = jobs
            .into_iter()
            .filter(|job| {
                job.state == "running"
                    && job
                        .invocation
                        .as_ref()
                        .map_or(job.project == checkout.project.name, |i| {
                            i.project == project
                        })
            })
            .collect();
        let sessions: Vec<_> = current
            .sessions
            .into_iter()
            .filter(|s| {
                s.project.as_deref() == Some(project)
                    && matches!(
                        s.icon,
                        deck_protocol::SurfaceIcon::ClaudeCode | deck_protocol::SurfaceIcon::Codex
                    )
                    && s.state != "ended"
            })
            .collect();
        let mut text = String::new();
        let mut data = json!({"checkout":checkout,"jobs":jobs,"agents":sessions});
        let mut success = true;
        match link.call(C::Inspect(item.project.id.clone())) {
            Ok(Reply::CheckoutStatus(status)) => {
                write!(
                    text,
                    "{}  {}",
                    status.branch,
                    status.head.as_deref().unwrap_or("unborn")
                )?;
                for file in &status.files {
                    write!(text, "\n  {}{} {}", file.index, file.work, file.path)?;
                }
                let modules: Vec<_> = status
                    .modules
                    .iter()
                    .filter(|m| m.dirty || m.checked_out.as_ref() != Some(&m.recorded))
                    .collect();
                for module in &modules {
                    write!(
                        text,
                        "\n  submodule {}  {}{}",
                        module.path,
                        module.checked_out.as_deref().unwrap_or("uninitialized"),
                        if module.dirty { " dirty" } else { "" }
                    )?;
                }
                data["branch"] = json!(status.branch);
                data["head"] = json!(status.head);
                data["files"] = json!(status.files);
                data["submodule_problems"] = json!(modules);
            }
            Ok(_) => bail!("expected checkout status"),
            Err(error) => {
                success = false;
                text = format!("{error:#}");
                data["error"] = json!(text);
            }
        }
        for session in sessions {
            write!(
                text,
                "\n  {}/{}  {}  {}",
                machine.name, session.id.0, session.state, session.title
            )?;
        }
        for job in jobs {
            write!(
                text,
                "\n  {}/{}  running  {}",
                machine.name, job.id, job.program
            )?;
        }
        Ok(Report {
            data,
            text,
            success,
        })
    })
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    project: &str,
    background: bool,
    seconds: u64,
    arguments: &[String],
    origin: Option<&control::JobOrigin>,
) -> anyhow::Result<u8> {
    ensure!(
        (1..=86400).contains(&seconds),
        "timeout must be 1 to 86400 seconds"
    );
    each(json, directory, project, |machine, _| {
        let connect = || Link::target(directory, &machine.key);
        let mut link = connect()?;
        let Reply::Job(started) = link
            .call(C::Run {
                project: project.to_owned(),
                arguments: arguments.to_owned(),
                seconds,
                origin: origin.cloned(),
            })
            .context("submitting job, inspect deck jobs before retrying")?
        else {
            bail!("expected job")
        };
        let address = format!("{}/{}", machine.name, started.id);
        if background {
            return Ok(Report {
                data: json!({"job":started}),
                text: address,
                success: true,
            });
        }
        // Bound memory regardless of command volume. Full logs stay on their hosts.
        let mut tail = Vec::new();
        let mut total = 0usize;
        let result = monitor(
            &mut link,
            connect,
            &started.id,
            Some(seconds + 5),
            |bytes| {
                total = total.saturating_add(bytes.len());
                tail.extend_from_slice(bytes);
                tail.drain(..tail.len().saturating_sub(65536));
                Ok(())
            },
        );
        let (job, expired) = match result {
            Ok(done) => done,
            Err(error) => {
                return Ok(Report {
                    success: false,
                    data: json!({"job":started,"error":format!("{error:#}")}),
                    text: format!("{address}  {error:#}"),
                });
            }
        };
        let success = !expired && job.state == "succeeded";
        let truncated = total > tail.len();
        let output = String::from_utf8_lossy(&tail);
        let state = if expired { "wait expired" } else { &job.state };
        let mut text = format!("{address}  {state}");
        if let Some(code) = job.exit {
            write!(text, "  exit {code}")?;
        }
        if truncated {
            write!(text, "  (last 64 KiB)")?;
        }
        if !output.is_empty() {
            write!(text, "\n{}", output.trim_end())?;
        }
        Ok(Report {
            success,
            data: json!({"job":job,"timeout":expired||job.state=="timeout","truncated":truncated,"output":output}),
            text,
        })
    })
}
