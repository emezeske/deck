//! Blocking file work runs off the UI thread, on private, key-pinned
//! connections. A remote-to-remote copy relays only one chunk at a time.
use crate::connection::{Connection, Status};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::{Command, Link, Reply},
    files::{CHUNK, Entry, FileCommand as Action, Kind},
    secure,
};
use std::{
    io::Write as _,
    net::ToSocketAddrs as _,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Clone)]
pub(crate) struct Peer {
    pub(crate) key: String,
    pub(crate) machine: String,
    pub(crate) address: String,
    pub(crate) local: bool,
}
impl Peer {
    pub(crate) fn from(connection: &Connection) -> Option<Self> {
        if !matches!(connection.status, Status::Connected) {
            return None;
        }
        let (key, address) = connection.host.as_ref()?;
        Some(Self {
            key: secure::key_to_hex(key),
            address: address.clone(),
            machine: connection.machine.clone(),
            local: connection.local,
        })
    }

    pub(crate) fn target(&self) -> crate::workspace::Target {
        use crate::workspace::Target;
        if self.local {
            Target::Local
        } else {
            Target::Remote {
                machine: self.machine.clone(),
                addresses: vec![self.address.clone()],
                key: Some(self.key.clone()),
            }
        }
    }
    pub(crate) fn connect(&self) -> anyhow::Result<Link> {
        let identity = secure::Identity::load_or_create()?;
        let mut failure = anyhow::anyhow!("host has no address");
        for address in self.address.to_socket_addrs()? {
            match Link::connect(address, &self.key, &identity) {
                Ok(link) => return Ok(link),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    pub(crate) fn files_link(&self, surface: deck_protocol::SurfaceId) -> anyhow::Result<Link> {
        let mut link = self.connect()?;
        done(&mut link, Action::FromFiles(surface)).with_context(|| {
            format!(
                "Opening Files on {}. Check that both hosts are up to date",
                self.machine
            )
        })?;
        Ok(link)
    }

    pub(crate) fn call(&self, action: Action) -> anyhow::Result<Reply> {
        self.connect()?.call(Command::File(action))
    }
}

#[derive(Clone)]
pub(crate) struct Selection {
    pub(crate) surface: deck_protocol::SurfaceId,
    pub(crate) peer: Peer,
    pub(crate) directory: String,
    pub(crate) entries: Vec<Entry>,
}

impl Selection {
    pub(crate) fn label(&self) -> String {
        if let [entry] = self.entries.as_slice() {
            entry.name.clone()
        } else {
            format!("{} items", self.entries.len())
        }
    }
}

/// Desktop paths always belong to the viewing machine. A Files
/// selection stays on its originating host even when viewed remotely.
#[derive(Clone)]
pub(crate) enum Input {
    Files(Selection),
    Desktop(Vec<String>),
}

impl Input {
    pub(crate) fn target(&self) -> crate::workspace::Target {
        match self {
            Self::Files(selection) => selection.peer.target(),
            Self::Desktop(_) => crate::workspace::Target::Local,
        }
    }

    pub(crate) fn same_host(&self, peer: &Peer) -> bool {
        match self {
            Self::Files(selection) => selection.peer.key == peer.key,
            Self::Desktop(_) => peer.local,
        }
    }

    pub(crate) fn paths(&self) -> Vec<String> {
        match self {
            Self::Files(selection) => selection
                .entries
                .iter()
                .map(|entry| join(&selection.directory, &entry.name))
                .collect(),
            Self::Desktop(paths) => paths.clone(),
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Files(selection) => selection.label(),
            Self::Desktop(paths) => {
                if let [one] = paths.as_slice() {
                    std::path::Path::new(one)
                        .file_name()
                        .map_or_else(|| one.clone(), |s| s.to_string_lossy().into_owned())
                } else {
                    format!("{} items", paths.len())
                }
            }
        }
    }

    /// Reuse Files' scoped read permission for images dragged into a draft.
    pub(crate) fn pictures(self) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let (mut reader, files) = self.open()?;
        let progress = Progress::default();
        let mut images = vec![];
        let mut total = 0_u64;
        for (directory, entry) in files {
            total = total.saturating_add(entry.size);
            ensure!(total <= 20 * 1024 * 1024, "Select up to 20 MiB of pictures");
            let mut data = Vec::new();
            stream(
                &mut reader,
                join(&directory, &entry.name),
                entry.size,
                false,
                &progress,
                |chunk| {
                    data.extend(chunk);
                    Ok(())
                },
            )?;
            images.push((entry.name, data));
        }
        Ok(images)
    }

    fn open(self) -> anyhow::Result<(Link, Vec<(String, Entry)>)> {
        match self {
            Self::Files(selection) => {
                let mut reader = selection.peer.connect()?;
                done(
                    &mut reader,
                    Action::CopySource {
                        surface: selection.surface,
                        directory: selection.directory.clone(),
                    },
                )?;
                let files = selection
                    .entries
                    .into_iter()
                    .map(|entry| (selection.directory.clone(), entry))
                    .collect();
                Ok((reader, files))
            }
            Self::Desktop(paths) => {
                let mut reader = Link::local()?;
                let Reply::Entries(entries) =
                    reader.call(Command::File(Action::NativeSource(paths.clone())))?
                else {
                    bail!("Expected desktop files")
                };
                ensure!(paths.len() == entries.len(), "Incomplete file selection");
                let mut files = Vec::new();
                for (path, entry) in paths.into_iter().zip(entries) {
                    let directory = std::path::Path::new(&path)
                        .parent()
                        .context("Cannot copy a volume")?;
                    files.push((directory.display().to_string(), entry));
                }
                Ok((reader, files))
            }
        }
    }
}

pub(crate) fn join(directory: &str, name: &str) -> String {
    if directory.starts_with('/') {
        format!("{}/{name}", directory.trim_end_matches('/'))
    } else {
        // Git and compiler diagnostics use forward slashes even on Windows.
        // Verbatim checkout paths require backslashes throughout.
        let root = directory.trim_end_matches(['/', '\\']);
        format!(r"{root}\{name}").replace('/', "\\")
    }
}

/// Interpret a path using the host's separators, even on a different OS.
pub(crate) fn tab_paths(path: &str, root: &str) -> (String, Option<String>) {
    let path = deck_protocol::paths::display_path(path);
    let root = deck_protocol::paths::display_path(root);
    let windows = !root.starts_with('/');
    let path = if windows {
        path.replace('/', "\\")
    } else {
        path.into_owned()
    };
    let separator = if windows { '\\' } else { '/' };
    let root = root.trim_end_matches(separator);
    let relative = path
        .get(..root.len())
        .filter(|prefix| {
            if windows {
                prefix.eq_ignore_ascii_case(root)
            } else {
                *prefix == root
            }
        })
        .and_then(|_| {
            let rest = &path[root.len()..];
            if rest.is_empty() {
                Some(".")
            } else {
                rest.strip_prefix(separator)
            }
        })
        .map(str::to_owned);
    (path, relative)
}

pub(crate) fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let (unit, scale) = if bytes < 1024 * 1024 {
        ("KB", 1024)
    } else if bytes < 1024 * 1024 * 1024 {
        ("MB", 1024 * 1024)
    } else {
        ("GB", 1024 * 1024 * 1024)
    };
    format!("{}.{} {unit}", bytes / scale, (bytes % scale) * 10 / scale)
}

fn valid_leaf(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

#[derive(Default)]
pub(crate) struct Progress {
    pub(crate) bytes: AtomicU64,
    pub(crate) cancelled: AtomicBool,
}

#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Transfer cancelled")
    }
}

impl Progress {
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        ensure!(!self.cancelled.load(Ordering::Relaxed), Cancelled);
        Ok(())
    }
}

struct Item {
    source: String,
    directory: String,
    entry: Entry,
}

pub(crate) struct Plan {
    reader: Link,
    writer: Link,
    destination: String,
    pub(crate) temporary_paths: Vec<String>,
    pub(crate) conflicts: std::collections::BTreeSet<String>,
    items: Vec<Item>,
    pub(crate) bytes: u64,
}

impl Plan {
    pub(crate) fn build(
        input: Input,
        destination: &Peer,
        folder: Option<(deck_protocol::SurfaceId, String)>,
        progress: &Progress,
    ) -> anyhow::Result<Self> {
        let same_host = input.same_host(destination);
        // The private links retain the selected files and confirmation
        // across navigation and the time spent in the dialog.
        let (mut reader, files) = input.open()?;
        let mut total = files.len();
        ensure!((1..=10_000).contains(&total), "Select 1 to 10,000 entries");
        let mut unique = std::collections::BTreeSet::new();
        for (_, entry) in &files {
            ensure!(
                unique.insert(entry.name.to_lowercase()),
                "Duplicate file name: {}",
                entry.name
            );
        }
        let names: Vec<_> = files.iter().map(|(_, entry)| entry.name.clone()).collect();
        let (writer, directory, existing, temporary_paths) = if let Some((surface, directory)) =
            folder
        {
            ensure!(
                !same_host || files.iter().all(|(source, _)| *source != directory),
                "Already in this folder"
            );
            let mut writer = destination.files_link(surface)?;
            let Reply::Conflicts(existing) = writer.call(Command::File(Action::CheckTargets {
                directory: directory.clone(),
                names,
            }))?
            else {
                bail!("Expected a list of existing files")
            };
            (writer, directory, existing, Vec::new())
        } else {
            let mut writer = destination.connect()?;
            let Reply::Text(directory) = writer.call(Command::File(Action::Temporary))? else {
                bail!("Expected a temporary folder")
            };
            let paths = names.iter().map(|name| join(&directory, name)).collect();
            (writer, directory, Vec::new(), paths)
        };
        let conflicts: std::collections::BTreeSet<_> = existing.into_iter().collect();
        let mut pending = vec![(directory.clone(), files, 0)];
        let mut items = Vec::new();
        let mut bytes = 0u64;
        while let Some((to, entries, depth)) = pending.pop() {
            ensure!(depth <= 64, "folder nesting exceeds the copy limit");
            for (folder, entry) in entries {
                progress.check()?;
                ensure!(
                    valid_leaf(&entry.name) && entry.kind != Kind::Link,
                    "cannot copy {}",
                    entry.name
                );
                let source = join(&folder, &entry.name);
                if entry.kind == Kind::Folder {
                    ensure!(
                        depth != 0 || !conflicts.contains(&entry.name),
                        "Cannot replace a file with a folder: {}",
                        entry.name
                    );
                    let path = join(&to, &entry.name);
                    if same_host {
                        ensure!(
                            path != source && !path.starts_with(&join(&source, "")),
                            "cannot copy a folder inside itself"
                        );
                    }
                    let Reply::Entries(children) =
                        reader.call(Command::File(Action::List(source.clone())))?
                    else {
                        bail!("expected a directory")
                    };
                    total += children.len();
                    ensure!(total <= 10_000, "copy limit is 10,000 entries");
                    let children = children
                        .into_iter()
                        .map(|child| (source.clone(), child))
                        .collect();
                    pending.push((path, children, depth + 1));
                } else {
                    bytes = bytes
                        .checked_add(entry.size)
                        .context("copy size overflow")?;
                }
                items.push(Item {
                    source,
                    directory: to.clone(),
                    entry,
                });
            }
        }
        Ok(Self {
            reader,
            writer,
            destination: directory,
            temporary_paths,
            conflicts,
            items,
            bytes,
        })
    }
    pub(crate) fn run(self, progress: &Progress) -> anyhow::Result<()> {
        let mut reader = self.reader;
        let mut writer = self.writer;
        for Item {
            source,
            directory,
            entry,
        } in self.items
        {
            progress.check()?;
            let name = entry.name;
            if entry.kind == Kind::Folder {
                done(
                    &mut writer,
                    Action::Create {
                        directory,
                        name,
                        folder: true,
                    },
                )?;
                continue;
            }
            let size = entry.size;
            let action = if directory == self.destination && self.conflicts.contains(&name) {
                Action::Replace {
                    directory,
                    name,
                    size,
                }
            } else {
                Action::Write {
                    directory,
                    name,
                    size,
                }
            };
            done(&mut writer, action)?;
            stream(&mut reader, source, entry.size, false, progress, |chunk| {
                done(&mut writer, Action::Append(chunk))
            })?;
            progress.check()?;
            done(&mut writer, Action::Finish)?;
        }
        if !self.temporary_paths.is_empty() {
            progress.check()?;
            done(&mut writer, Action::KeepTemporary)?;
        }
        Ok(())
    }
}

fn done(link: &mut Link, action: Action) -> anyhow::Result<()> {
    ensure!(
        matches!(link.call(Command::File(action))?, Reply::Done),
        "unexpected response"
    );
    Ok(())
}

fn stream(
    reader: &mut Link,
    path: String,
    size: u64,
    preview: bool,
    progress: &Progress,
    mut write: impl FnMut(Vec<u8>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    done(
        reader,
        Action::Read {
            path,
            size,
            preview,
        },
    )?;
    let mut remaining = size;
    loop {
        progress.check()?;
        let Reply::Chunk(chunk) = reader.call(Command::File(Action::Next))? else {
            bail!("expected file data")
        };
        ensure!(
            chunk.len() == usize::try_from(remaining).unwrap_or(usize::MAX).min(CHUNK),
            "unexpected chunk size"
        );
        let count = chunk.len() as u64;
        if count > 0 {
            write(chunk)?;
        }
        progress.bytes.fetch_add(count, Ordering::Relaxed);
        remaining -= count;
        if remaining == 0 {
            return Ok(());
        }
    }
}

pub(crate) fn preview(
    target: &crate::workspace::Target,
    path: String,
    size: u64,
    progress: &Progress,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let (_, extension) = path.rsplit_once('.').context("missing extension")?;
    ensure!(
        Kind::can_download_preview(&path) && extension.chars().all(|c| c.is_ascii_alphanumeric()),
        "no preview for this format"
    );
    let html = Kind::is_html(&path);
    let mut file = tempfile::Builder::new()
        .prefix("deck-")
        .suffix(&format!(".{extension}"))
        .tempfile()?;
    stream(
        &mut target.connect()?,
        path,
        size,
        true,
        progress,
        |chunk| Ok(file.write_all(&chunk)?),
    )
    .with_context(|| {
        if html {
            "Downloading HTML requires a host with HTML preview support"
        } else {
            "Downloading media"
        }
    })?;
    file.flush()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tab_paths_respect_host_separators_and_directory_boundaries() {
        assert_eq!(
            tab_paths("C:/src/lib/a.md", r"c:\src"),
            (r"C:\src\lib\a.md".into(), Some(r"lib\a.md".into()))
        );
        assert_eq!(
            tab_paths(r"C:\src\a", r"\\?\C:\src").1.as_deref(),
            Some("a")
        );
        assert_eq!(tab_paths("/src2/a", "/src").1, None);
        assert_eq!(tab_paths("/src/a", "/src").1.as_deref(), Some("a"));
        assert_eq!(tab_paths("/src", "/src").1.as_deref(), Some("."));
    }

    #[test]
    fn joins_use_the_originating_machine_separator() {
        assert_eq!(join("/", "tmp"), "/tmp");
        assert_eq!(join("C:\\", "tmp"), "C:\\tmp");
        assert_eq!(
            join(r"\\?\C:\work", "src/main.rs"),
            r"\\?\C:\work\src\main.rs"
        );
        assert_eq!(join("/work", r"src/a\b"), r"/work/src/a\b");
        assert!(!valid_leaf("../unsafe"));
        assert!(!valid_leaf("C:other"));
    }
}
