use anyhow::{Context as _, bail};
use deck_protocol::{
    control::{Command, Directory, Link, Machine, Reply},
    data::{Entry, GENERAL, Kind, Request},
};
use serde_json::json;
use std::fmt::Write as _;

#[derive(clap::Subcommand)]
pub(super) enum Action {
    /// Create a folder with an ABOUT.md for this project and print its path.
    New {
        /// task: until the task is finished. cache: can be made again. keep: until the Captain says otherwise.
        folder: Kind,
        name: String,
        /// What it holds, in one line.
        #[arg(long)]
        about: String,
        /// How to make it again. Required for cache.
        #[arg(long)]
        remake: Option<String>,
        /// A folder this one uses, such as `keep/recordings` or `OTHER_PROJECT:cache/models`. Repeatable.
        #[arg(long, value_name = "FOLDER/NAME")]
        needs: Vec<String>,
    },
    /// List this project's folders on every machine with their sizes, what needs them and what is wrong with them. Changes nothing.
    List {
        /// Include every project.
        #[arg(long)]
        all_projects: bool,
        #[arg(long)]
        machine: Option<String>,
    },
}

/// None outside any project.
fn project(directory: &Directory, selector: Option<&str>) -> anyhow::Result<Option<String>> {
    if selector.is_some() {
        return super::project_id(directory, selector).map(Some);
    }
    let folder = std::env::current_dir()?.canonicalize()?;
    Ok(directory
        .local
        .projects
        .iter()
        .find(|item| folder.starts_with(&item.path))
        .map(|item| item.project.id.clone()))
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    selector: Option<&str>,
    action: Action,
) -> anyhow::Result<u8> {
    let project = project(directory, selector)?;
    match action {
        Action::New {
            folder,
            name,
            about,
            remake,
            needs,
        } => {
            let request = Request::Create {
                project,
                session: super::session_id()?,
                folder,
                name,
                about,
                remake,
                needs,
            };
            let Reply::Text(path) = Link::local()?.call(Command::Data(request))? else {
                bail!("expected the new folder")
            };
            super::emit(json, &path, &path)?;
            Ok(0)
        }
        Action::List {
            all_projects,
            machine,
        } => {
            let name = match &project {
                _ if all_projects => None,
                None => Some(GENERAL.to_owned()),
                Some(id) => {
                    let name = &directory.project(id)?.name;
                    Some(name.split('/').next().unwrap_or(name).to_owned())
                }
            };
            list(json, directory, name.as_ref(), machine.as_deref())
        }
    }
}

fn list(
    json: bool,
    directory: &Directory,
    project: Option<&String>,
    only: Option<&str>,
) -> anyhow::Result<u8> {
    let machines: Vec<_> = match only {
        Some(name) => vec![directory.machine(name)?],
        None => std::iter::once(&directory.local)
            .chain(directory.peers.iter().map(|peer| &peer.machine))
            .collect(),
    };
    let ask = |machine: &Machine| -> anyhow::Result<Vec<Entry>> {
        let request = Command::Data(Request::List {
            project: project.cloned(),
        });
        let Reply::Data(entries) = Link::target(directory, &machine.key)?
            .call(request)
            .context("listing its folders, which needs a current Deck there")?
        else {
            bail!("expected folders")
        };
        Ok(entries)
    };
    let mut data = Vec::new();
    let mut text = Vec::new();
    let mut failed = false;
    std::thread::scope(|scope| {
        let ask = &ask;
        let answers: Vec<_> = machines
            .iter()
            .map(|machine| {
                std::thread::Builder::new()
                    .name("agent-data".into())
                    .spawn_scoped(scope, move || ask(machine))
            })
            .collect();
        for (machine, answer) in machines.iter().zip(answers) {
            let entries = answer
                .map_err(anyhow::Error::from)
                .and_then(|task| task.join().map_err(|_| anyhow::anyhow!("worker failed"))?);
            match entries {
                Ok(entries) => {
                    text.extend(entries.iter().map(|entry| line(&machine.name, entry)));
                    data.push(json!({"machine": machine.name, "folders": entries}));
                }
                Err(error) => {
                    failed = true;
                    text.push(format!("{}  {error:#}", machine.name));
                    data.push(json!({"machine": machine.name, "error": format!("{error:#}")}));
                }
            }
        }
    });
    if text.is_empty() {
        text.push("No folders".to_owned());
    }
    super::emit(json, &data, text.join("\n"))?;
    Ok(u8::from(failed))
}

fn line(machine: &str, entry: &Entry) -> String {
    let mut text = format!(
        "{machine}  {}  {}{}  {}{}  {}",
        entry.project,
        entry.folder.name(),
        entry
            .name
            .as_ref()
            .map_or_else(String::new, |name| format!("/{name}")),
        if entry.complete { "" } else { "at least " },
        size(entry.bytes),
        entry.about.as_deref().unwrap_or_default()
    );
    text.truncate(text.trim_end().len());
    let details = [("needs", &entry.needs), ("needed by", &entry.needed_by)]
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(label, list)| format!("{label} {}", list.join(", ")))
        .chain(
            entry
                .problems
                .iter()
                .map(|problem| format!("PROBLEM: {problem}")),
        );
    for detail in details {
        write!(text, "\n    {detail}").expect("formatting into a String is infallible");
    }
    text
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0;
    let mut scale = 1_u64;
    while unit + 1 < UNITS.len() && bytes / scale >= 1024 {
        scale *= 1024;
        unit += 1;
    }
    let tenths = u128::from(bytes) * 10 / u128::from(scale);
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_line_shows_its_size_links_and_problems() {
        let entry = Entry {
            project: "synth/wind".into(),
            folder: Kind::Task,
            name: Some("presets".into()),
            path: "/x".into(),
            bytes: 1536 << 20,
            complete: false,
            about: Some("Wind presets".into()),
            needs: vec!["keep/wind".into()],
            needed_by: Vec::new(),
            problems: vec!["needs keep/wind, which is gone".into()],
        };
        assert_eq!(
            line("mac", &entry),
            "mac  synth/wind  task/presets  at least 1.5 GiB  Wind presets\n    needs keep/wind\n    PROBLEM: needs keep/wind, which is gone"
        );
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(u64::MAX), "16777215.9 TiB");
    }
}
