use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

const LIMIT: usize = 4 * 1024 * 1024;

struct Log {
    file: File,
    path: PathBuf,
    remaining: usize,
    lost: Option<Lost>,
}

/// Writes that failed since the log last accepted one, reported in the log
/// once it accepts writes again.
#[derive(Debug)]
struct Lost {
    writes: u64,
    first: io::Error,
}

impl Log {
    fn open(path: PathBuf) -> io::Result<Self> {
        if path.try_exists()? {
            fs::rename(&path, path.with_extension("previous.log"))?;
        }
        Ok(Self {
            file: super::new_file(&path)?,
            path,
            remaining: LIMIT,
            lost: None,
        })
    }

    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            let lost = self.lost.take();
            *self = Self::open(self.path.clone())?;
            self.lost = lost;
        }
        let written = self.file.write(&bytes[..bytes.len().min(self.remaining)])?;
        self.remaining -= written;
        Ok(written)
    }

    fn write_notice(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.write_some(bytes)? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                written => bytes = &bytes[written..],
            }
        }
        Ok(())
    }

    /// Records a failed write and claims it succeeded, so the caller
    /// moves on to the next event.
    fn drop_write(&mut self, bytes: &[u8], error: io::Error) -> usize {
        match &mut self.lost {
            Some(lost) => lost.writes += 1,
            None => {
                self.lost = Some(Lost {
                    writes: 1,
                    first: error,
                });
            }
        }
        bytes.len()
    }
}

// A failed write is swallowed here, never returned. tracing-subscriber
// reports a writer's error with `eprintln!`, and the host's stderr is a file
// on the same disk: when the disk fills, that `eprintln!` panics. Worse, it
// panics inside `on_event` while this log's lock is held, so the lock is
// poisoned and every later event on every thread panics too, even once space
// is freed. That wedged a macOS host. The failure is reported in the log
// itself as soon as it accepts writes again.
impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(lost) = self.lost.take() {
            let notice = format!(
                "log: {} writes failed and were dropped, the first with: {}\n",
                lost.writes, lost.first
            );
            if let Err(error) = self.write_notice(notice.as_bytes()) {
                self.lost = Some(lost);
                return Ok(self.drop_write(bytes, error));
            }
        }
        match self.write_some(bytes) {
            Ok(written) => Ok(written),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
            Err(error) => Ok(self.drop_write(bytes, error)),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        if let Err(error) = self.file.flush() {
            self.drop_write(&[], error);
        }
        Ok(())
    }
}

/// The log behind a lock that a panic cannot poison for good.
/// tracing-subscriber's own `Mutex` writer panics on a poisoned lock, which
/// would turn one panic while logging into a panic in every later event.
struct SharedLog(Mutex<Log>);

struct LogWriter<'a>(MutexGuard<'a, Log>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLog {
    type Writer = LogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        // A panic mid-write leaves at worst a partial line or a missed
        // rotation; the log stays usable.
        LogWriter(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Write for LogWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Keep one previous log across restarts, even when the last run crashed.
pub fn init_log(role: &str) {
    let log = deck_protocol::paths::state_dir().and_then(|state| {
        let directory = state.join(role);
        fs::create_dir_all(&directory)?;
        Ok(Log::open(directory.join(format!("{role}.log")))?)
    });
    // Internal errors are printed with `eprintln!`, which panics when stderr
    // cannot be written, as on a full disk. The log reports its own failures.
    let builder = tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false)
        .log_internal_errors(false);
    match log {
        Ok(writer) => builder.with_writer(SharedLog(Mutex::new(writer))).init(),
        Err(error) => {
            builder.with_writer(io::stderr).init();
            tracing::warn!(%error, "opening log");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_and_restart_keep_the_previous_log() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("client.log");
        let previous = root.path().join("client.previous.log");
        let mut log = Log::open(path.clone()).unwrap();
        log.remaining = 3;
        log.write_all(b"abcdef").unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"abc");
        drop(log);
        drop(Log::open(path).unwrap());
        assert_eq!(fs::read(previous).unwrap(), b"def");
    }

    #[test]
    fn failed_writes_are_dropped_then_reported_once_the_log_recovers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("host.log");
        let mut log = Log::open(path.clone()).unwrap();
        // A read-only handle fails every write, standing in for a full disk.
        log.file = File::open(&path).unwrap();
        log.write_all(b"lost one\n").unwrap();
        log.write_all(b"lost two\n").unwrap();
        log.file = File::options().append(true).open(&path).unwrap();
        log.write_all(b"kept\n").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let (notice, rest) = text.split_once('\n').unwrap();
        assert!(
            notice.starts_with("log: 2 writes failed and were dropped, the first with: "),
            "{notice}"
        );
        assert_eq!(rest, "kept\n");
    }

    #[test]
    fn a_panic_while_logging_does_not_break_later_events() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("host.log");
        let shared = SharedLog(Mutex::new(Log::open(path.clone()).unwrap()));
        fn make(shared: &SharedLog) -> LogWriter<'_> {
            tracing_subscriber::fmt::MakeWriter::make_writer(shared)
        }
        let panicked = std::panic::catch_unwind(|| {
            let _writer = make(&shared);
            panic!("panicking while the log is locked");
        });
        assert!(panicked.is_err());
        assert!(shared.0.is_poisoned());
        make(&shared).write_all(b"after\n").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"after\n");
    }
}
