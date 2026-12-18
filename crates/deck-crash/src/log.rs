use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;

const LIMIT: usize = 4 * 1024 * 1024;

struct Log {
    file: File,
    path: PathBuf,
    remaining: usize,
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
        })
    }
}

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            *self = Self::open(self.path.clone())?;
        }
        let written = self.file.write(&bytes[..bytes.len().min(self.remaining)])?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Keep one previous log across restarts, even when the last run crashed.
pub fn init_log(role: &str) {
    let log = deck_protocol::paths::state_dir().and_then(|state| {
        let directory = state.join(role);
        fs::create_dir_all(&directory)?;
        Ok(Log::open(directory.join(format!("{role}.log")))?)
    });
    let builder = tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false);
    match log {
        Ok(writer) => builder.with_writer(Mutex::new(writer)).init(),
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
}
