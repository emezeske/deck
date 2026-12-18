//! Out-of-process crash reports for the Deck client and host.

mod log;
mod monitor;
mod stack;
mod watch;

pub use log::init_log;
pub use watch::{Pulse, watch_ui};

use anyhow::{Context as _, Result};
use deck_protocol::{
    diagnostics::{self, TEXT_LIMIT},
    paths,
};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn folder() -> Result<PathBuf> {
    let root = paths::state_dir()?.join("crashes");
    #[cfg(feature = "test-support")]
    let root = std::env::var_os("DECK_TEST_REPORTS").map_or(root, PathBuf::from);
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&root)?;
    anyhow::ensure!(
        root.symlink_metadata()?.is_dir(),
        "expected a private reports folder"
    );
    Ok(root)
}

fn new_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.create_new(true).write(true).open(path)
}

struct Report {
    base: PathBuf,
    header: String,
}

impl Report {
    fn new(root: &Path, role: &str, pid: u32, title: &str) -> Self {
        let now = jiff::Timestamp::now();
        let base = root.join(format!("{}-{role}-{pid}", now.as_nanosecond()));
        let machine = paths::machine_name();
        let instance = paths::instance_name().unwrap_or_else(|| "default".into());
        let build = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let revision = option_env!("DECK_REVISION").unwrap_or("unversioned");
        let text =
            format!("{title}\n{now}  {machine}  {role} {pid}  {build}  {revision}  {instance}\n");
        #[cfg(feature = "test-support")]
        let mut text = text;
        #[cfg(feature = "test-support")]
        if let (Ok(seed), Ok(rounds)) = (
            std::env::var("DECK_FUZZ_SEED"),
            std::env::var("DECK_FUZZ_ROUNDS"),
        ) {
            text.push_str("Replay with cargo xtask fuzz ");
            text.push_str(&seed);
            text.push(' ');
            text.push_str(&rounds);
            text.push('\n');
        }
        Self { base, header: text }
    }

    fn publish(&self, details: &str) -> Result<()> {
        let text = format!("{}{details}\n", self.header);
        let root = self.base.parent().context("missing reports folder")?;
        // A disposable test directory may already have gone away.
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        file.write_all(&text.as_bytes()[..text.floor_char_boundary(TEXT_LIMIT)])?;
        file.persist(self.base.with_extension("txt"))?;
        if let Err(error) = prune(root) {
            tracing::error!(%error, "pruning old diagnostics");
        }
        Ok(())
    }
}

fn report(root: &Path, role: &str, pid: u32, title: &str, details: &str) -> Result<PathBuf> {
    let report = Report::new(root, role, pid, title);
    report.publish(details)?;
    Ok(report.base)
}

fn prune(root: &Path) -> Result<()> {
    let mut reports = Vec::new();
    let mut dumps = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let file = entry?;
        let name = file.file_name();
        let Some((id, ext)) = name.to_str().and_then(|s| s.rsplit_once('.')) else {
            continue;
        };
        if !diagnostics::valid_id(id) || !file.file_type()?.is_file() {
            continue;
        }
        match ext {
            "txt" => reports.push(file.path()),
            "dmp" => dumps.push(file.path()),
            "partial"
                if file
                    .metadata()?
                    .modified()?
                    .elapsed()
                    .is_ok_and(|age| age.as_secs() > 3600) =>
            {
                std::fs::remove_file(file.path())?;
            }
            _ => {}
        }
    }
    for (mut files, keep) in [(reports, diagnostics::KEEP), (dumps, 8)] {
        files.sort_unstable();
        for path in files.into_iter().rev().skip(keep) {
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

/// Enter the monitor before logging, locking state, or launching a GUI.
#[must_use]
pub fn monitor_mode(role: &'static str) -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("--crash-monitor")) {
        return false;
    }
    if let Err(error) = monitor::serve(role) {
        // Before the handshake the parent reads stdout. Once connected it
        // closes the pipe and the report survives even if the parent died.
        let _sent = writeln!(std::io::stdout(), "error: {error:#}");
        if let Ok(root) = folder() {
            let _saved = report(
                &root,
                role,
                std::process::id(),
                "Crash monitor failed",
                &format!("{error:#}"),
            );
        }
    }
    true
}

/// Keep the handler attached for the lifetime of the client or host.
pub struct Guard {
    _handler: crash_handler::CrashHandler,
    client: std::sync::Arc<minidumper::Client>,
}

impl Guard {
    /// `AppKit` can exit inside its event loop without unwinding main.
    pub fn clean_exit(&self) {
        if let Err(error) = self.client.send_message(0, []) {
            tracing::error!(%error, "sending clean exit to crash monitor");
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.clean_exit();
    }
}

pub fn start(role: &'static str) -> Result<Guard> {
    let started = Instant::now();
    let root = folder()?;
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        let trace = std::backtrace::Backtrace::force_capture();
        // A failed assertion can print two entire documents. Reserve space
        // for the stack even when the panic message exceeds the report limit.
        let mut details = format!("Thread {name}  {:?}\n{info}", thread.id());
        if details.len() > TEXT_LIMIT / 2 {
            details.truncate(details.floor_char_boundary(TEXT_LIMIT / 2));
            details.push_str(" [truncated]");
        }
        use std::fmt::Write as _;
        write!(details, "\nStack\n{trace}").expect("String writes cannot fail");
        match report(&root, role, std::process::id(), "Rust panic", &details) {
            Ok(base) => {
                let _reported = writeln!(
                    std::io::stderr(),
                    "Deck panic report {}",
                    base.with_extension("txt").display()
                );
            }
            Err(error) => {
                let _reported = writeln!(std::io::stderr(), "Saving panic report: {error:#}");
            }
        }
        previous(info);
    }));
    let guard = monitor::connect().context("starting external crash monitor")?;
    tracing::info!(?role, elapsed = ?started.elapsed(), "crash monitor ready");
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_only_removes_old_reports_and_dumps() {
        let root = tempfile::tempdir().unwrap();
        let path = |number, ext| root.path().join(format!("{number:019}-client-7.{ext}"));
        for number in 1..=36 {
            for ext in ["txt", "dmp"] {
                std::fs::write(path(number, ext), []).unwrap();
            }
        }
        let other = root.path().join("unrelated.txt");
        std::fs::write(&other, []).unwrap();
        prune(root.path()).unwrap();
        assert!(other.exists());
        for number in 1..=36 {
            assert_eq!(path(number, "txt").exists(), number > 4);
            assert_eq!(path(number, "dmp").exists(), number > 28);
        }
    }
}
