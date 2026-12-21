//! Local links and images stay in the registered checkout, or in the
//! containing folder for a standalone Markdown document.
use super::{Host, lock, transfer};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceId, SurfaceKind,
    control::Reply,
    files::{FileCommand, Kind},
};
use std::path::Path;

fn extension(path: &str) -> String {
    path.rsplit_once('.')
        .map_or_else(String::new, |(_, ext)| ext.to_ascii_lowercase())
}

fn relative(document: &str, link: &str) -> anyhow::Result<String> {
    let path =
        percent_encoding::percent_decode_str(link.split(['#', '?']).next().unwrap_or_default())
            .decode_utf8()?;
    ensure!(
        !path.starts_with('/') && !path.contains(['\\', ':']),
        "expected a relative link"
    );
    let mut parts: Vec<_> = document.split('/').collect();
    parts.pop();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().context("link leaves project")?;
            }
            name => parts.push(name),
        }
    }
    let name = parts.join("/");
    transfer::validate(&name)?;
    Ok(name)
}

struct DocumentRoot {
    path: String,
    directory: cap_std::fs::Dir,
}

fn contents(checkout: &DocumentRoot, path: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
    let (bytes, _) =
        transfer::bounded_contents(&checkout.directory, path, limit)?.context("file missing")?;
    Ok(bytes)
}

impl Host {
    pub(crate) fn validate_document(
        &self,
        kind: &SurfaceKind,
        directory: &str,
    ) -> anyhow::Result<()> {
        if *kind == SurfaceKind::Output {
            let project = self
                .work
                .session_project(directory)
                .context("Output needs a registered project")?;
            let item = self.work.checkout(&project.id)?;
            ensure!(
                dunce::simplified(Path::new(&item.path)) == Path::new(directory),
                "Output must use checkout root"
            );
        }
        if let SurfaceKind::Subagent {
            parent,
            agent,
            title,
        } = kind
        {
            return SurfaceKind::validate_subagent(parent, agent, title);
        }
        let SurfaceKind::Markdown { path } = kind else {
            return Ok(());
        };
        ensure!(
            matches!(extension(path).as_str(), "md" | "markdown"),
            "expected a Markdown file"
        );
        let directory_handle = if let Some(project) = self.work.session_project(directory) {
            let item = self.work.checkout(&project.id)?;
            ensure!(
                dunce::simplified(Path::new(&item.path)) == Path::new(directory),
                "preview must use checkout root"
            );
            transfer::root(&item)?
        } else {
            super::file_stream::document_parent(self, directory, path)?
        };
        contents(
            &DocumentRoot {
                path: directory.to_owned(),
                directory: directory_handle,
            },
            path,
            2 << 20,
        )?;
        Ok(())
    }

    pub(super) fn preview(&self, directory: &str, path: &str) -> anyhow::Result<Reply> {
        let file = dunce::canonicalize(Path::new(directory).join(path))?;
        let project = self
            .work
            .session_project(file.to_str().context("invalid file name")?);
        let checkout = project
            .map(|project| self.work.checkout(&project.id))
            .transpose()?;
        let root = match &checkout {
            Some(item) => dunce::simplified(Path::new(&item.path)),
            None => file.parent().context("document has no parent")?,
        };
        let path = file
            .strip_prefix(root)?
            .to_str()
            .context("invalid file name")?
            .replace(std::path::MAIN_SEPARATOR, "/");
        Ok(Reply::Opened(self.open(
            &SurfaceKind::Markdown { path },
            root.display().to_string(),
        )?))
    }

    fn preview_source(&self, id: SurfaceId) -> anyhow::Result<(DocumentRoot, SurfaceKind)> {
        let info = self.surface(id)?.program.info();
        if info.project.is_none() {
            let SurfaceKind::Markdown { path } = &info.kind else {
                bail!("expected Markdown");
            };
            let directory = super::file_stream::document_parent(self, &info.directory, path)?;
            return Ok((
                DocumentRoot {
                    path: info.directory,
                    directory,
                },
                info.kind,
            ));
        }
        let item = lock(&self.work.registry)
            .projects
            .iter()
            .find(|p| {
                Some(&p.project.id) == info.project.as_ref()
                    && dunce::simplified(Path::new(&p.path)) == Path::new(&info.directory)
            })
            .context("preview project changed")?
            .clone();
        ensure!(
            item.path == super::projects::folder(Path::new(&item.path))?,
            "project moved"
        );
        let directory = transfer::root(&item)?;
        Ok((
            DocumentRoot {
                path: item.path,
                directory,
            },
            info.kind,
        ))
    }

    pub(super) fn follow_document(&self, id: SurfaceId, link: &str) -> anyhow::Result<Reply> {
        let (item, SurfaceKind::Markdown { path }) = self.preview_source(id)? else {
            bail!("expected Markdown")
        };
        let edit = link.is_empty();
        let path = if edit { path } else { relative(&path, link)? };
        contents(&item, &path, 2 << 20)?;
        if !edit && matches!(extension(&path).as_str(), "md" | "markdown") {
            return self.preview(&item.path, &path);
        }
        let path = Path::new(&item.path).join(path).display().to_string();
        super::file_stream::FileStream::default().run(
            self,
            FileCommand::Edit {
                path,
                line: 1,
                column: 1,
            },
        )
    }

    pub(super) fn document(&self, id: SurfaceId, known: Option<&str>) -> anyhow::Result<Reply> {
        let (item, SurfaceKind::Markdown { path }) = self.preview_source(id)? else {
            bail!("expected Markdown")
        };
        let absolute = dunce::simplified(Path::new(&item.path)).join(&path);
        if let Err(error) = self.surface(id)?.program.watch_document(&absolute, None) {
            tracing::warn!(%error, "Markdown watcher unavailable");
        }
        let lines = self
            .lock_surfaces()
            .values()
            .flat_map(|s| s.program.buffers())
            .find_map(|b| {
                if Path::new(&b.path) == absolute {
                    b.lines
                } else {
                    None
                }
            });
        let modified = lines.is_some();
        let text = if let Some(lines) = lines {
            ensure!(
                lines.iter().map(|s| s.len() + 1).sum::<usize>() <= 2 << 20,
                "Markdown exceeds 2 MiB"
            );
            lines.join("\n")
        } else {
            String::from_utf8(contents(&item, &path, 2 << 20)?)?
        };
        let revision = format!("{modified}-{}", blake3::hash(text.as_bytes()));
        if known == Some(&revision) {
            return Ok(Reply::Done);
        }
        Ok(Reply::Document {
            revision,
            text,
            modified,
        })
    }

    pub(super) fn asset(&self, id: SurfaceId, link: &str) -> anyhow::Result<Reply> {
        let (item, kind) = self.preview_source(id)?;
        let name = match kind {
            SurfaceKind::Markdown { path } => {
                let name = relative(&path, link)?;
                ensure!(
                    Kind::of(&name) == Kind::Image,
                    "only local images are supported"
                );
                name
            }
            _ => bail!("no assets for this tab"),
        };
        Ok(Reply::Chunk(contents(&item, &name, 8 << 20)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links_stay_in_checkout() {
        assert_eq!(
            relative("doc/intro.md", "../my%20image.png#id").unwrap(),
            "my image.png"
        );
        for path in [
            "../../file",
            "%2e%2e/%2E%2E/a",
            "//url",
            "../.env",
            "https://url",
            "C:/x",
            r"..\x",
        ] {
            assert!(relative("doc/intro.md", path).is_err(), "{path}");
        }
    }
}
