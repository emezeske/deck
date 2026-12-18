use super::{C, Directory, Link, Reply, emit};
use anyhow::{Context as _, Result, bail};
use deck_protocol::{
    control::{Machine, valid_name},
    diagnostics::Request,
    paths,
};
use serde_json::json;

#[derive(clap::Subcommand)]
pub(super) enum Report {
    /// Show a report by id or machine/id.
    Show { id: String },
    /// Show just the captured frames.
    Stack { id: String },
}

fn peer_selector<'a>(directory: &Directory, peer: &'a Machine) -> &'a str {
    if valid_name(&peer.name)
        && directory
            .machine(&peer.name)
            .is_ok_and(|found| found.key == peer.key)
    {
        &peer.name
    } else {
        &peer.key
    }
}

fn remote(directory: &Directory, machine: &str, request: Request) -> Result<String> {
    let reply = Link::target(directory, machine)?.call(C::Diagnostics(request))?;
    let Reply::Text(text) = reply else {
        bail!("unexpected diagnostics reply")
    };
    Ok(text)
}

fn get(machine: Option<&str>, request: Request) -> Result<String> {
    match machine {
        None | Some("local") => request.run(),
        Some(name) if name == paths::machine_name() => request.run(),
        Some(name) => remote(&Link::local()?.directory()?, name, request),
    }
}

pub(super) fn list(json: bool, all: bool, machine: Option<&str>) -> Result<u8> {
    let local = paths::machine_name();
    let mut listings = vec![(
        machine.unwrap_or(&local).to_owned(),
        get(machine, Request::List)?,
    )];
    let mut failures = Vec::new();
    if all {
        let directory = Link::local()?
            .directory()
            .context("listing other machines requires a running local host")?;
        for peer in &directory.peers {
            let name = peer_selector(&directory, &peer.machine);
            if !peer.online {
                failures.push(format!("{name} offline"));
                continue;
            }
            match remote(&directory, name, Request::List) {
                Ok(text) => listings.push((name.to_owned(), text)),
                Err(error) => failures.push(format!("{name} {error:#}")),
            }
        }
    }
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for (name, text) in listings {
        for row in text.lines() {
            let (id, summary) = row.split_once("  ").context("invalid report listing")?;
            let id = format!("{name}/{id}");
            lines.push(format!("{id}  {summary}"));
            rows.push(json!({"id":id, "summary":summary}));
        }
    }
    if lines.is_empty() {
        lines.push("No reports".into());
    }
    lines.extend(failures.iter().cloned());
    emit(
        json,
        &json!({"reports":rows, "unavailable":failures}),
        lines.join("\n"),
    )?;
    Ok(u8::from(!failures.is_empty()))
}

pub(super) fn report(json: bool, action: Report) -> Result<u8> {
    let (full, stack) = match action {
        Report::Show { id } => (id, false),
        Report::Stack { id } => (id, true),
    };
    let (machine, id) = full
        .split_once('/')
        .map_or((None, full.as_str()), |(m, id)| (Some(m), id));
    let text = get(
        machine,
        Request::Report {
            id: id.into(),
            stack,
        },
    )?;
    emit(json, &json!({"id":full, "text":text}), text.trim_end())?;
    Ok(0)
}

pub(super) fn logs(json: bool, machine: Option<&str>, host: bool, previous: bool) -> Result<u8> {
    let text = get(machine, Request::Log { host, previous })?;
    emit(json, &text, text.trim_end())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Peer;

    #[test]
    fn listing_ids_resolve_to_the_intended_peer_even_with_duplicate_names() {
        let mut directory = Directory {
            local: Machine {
                name: "desktop".into(),
                key: "a".repeat(64),
                ..Machine::default()
            },
            peers: vec![Peer {
                machine: Machine {
                    key: "b".repeat(64),
                    ..Machine::default()
                },
                online: true,
                address: None,
                seen: None,
            }],
        };
        for name in ["laptop", "desktop", "local", "laptop/2"] {
            directory.peers[0].machine.name = name.into();
            let peer = &directory.peers[0].machine;
            let selector = peer_selector(&directory, peer);
            assert!(!selector.contains('/'));
            assert_eq!(directory.machine(selector).unwrap().key, peer.key);
        }
    }
}
