//! Each process has a private monitor. It can still write a dump when the
//! process that owns the windows or terminals can no longer allocate.
use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context as _, Result};
use crash_handler::{CrashEventResult, CrashHandler};
use minidumper::{Client, LoopAction, Server, SocketName};

use crate::{folder, report, stack};

const START: Duration = Duration::from_secs(5);

pub(super) fn connect() -> Result<crate::Guard> {
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .args([
            "--crash-monitor",
            &std::process::id().to_string(),
            &stack::anchor().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let output = child.stdout.take().context("monitor pipe")?;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("crash-connect".into())
        .spawn(move || {
            let open = || -> Result<Client> {
                let mut line = String::new();
                BufReader::new(output).read_line(&mut line)?;
                let socket = line.trim_end();
                anyhow::ensure!(!socket.is_empty(), "monitor exited before initialization");
                if let Some(error) = socket.strip_prefix("error: ") {
                    anyhow::bail!("{error}");
                }
                Ok(Client::with_name(SocketName::path(socket))?)
            };
            let _connected = sender.send(open());
        })?;
    let client = match receiver
        .recv_timeout(START)
        .context("waiting for crash monitor")
        .and_then(|client| client)
    {
        Ok(client) => Arc::new(client),
        Err(error) => {
            if let Err(stop) = child.kill() {
                tracing::warn!(%stop, "stopping failed crash monitor");
            }
            return Err(error);
        }
    };
    let transport = client.clone();
    // SAFETY: Use only the preconnected transport and signal-safe system
    // calls. Do not format, log, allocate or take Deck locks here.
    let event = unsafe {
        crash_handler::make_crash_event(move |context| {
            let captured = transport.request_dump(context).is_ok();
            // On macOS crash-handler returns from the SIGABRT handler after
            // simulating a Mach exception. A signal sent from outside would
            // leave the process alive with its one-shot monitor gone.
            #[cfg(target_os = "macos")]
            if context.exception.as_ref().is_some_and(|exception| {
                exception.kind == crash_handler::ExceptionType::Software as u32
                    && exception.code == 0x0001_0003 // EXC_SOFT_SIGNAL
                    && exception.subcode == Some(libc::SIGABRT as u64)
            }) {
                let previous = libc::signal(libc::SIGABRT, libc::SIG_DFL);
                if previous == libc::SIG_ERR || libc::kill(libc::getpid(), libc::SIGABRT) != 0 {
                    libc::_exit(128 + libc::SIGABRT);
                }
            }
            CrashEventResult::Handled(captured)
        })
    };
    let handler = CrashHandler::attach(event)?;
    #[cfg(target_os = "linux")]
    handler.set_ptracer(Some(child.id()));
    std::thread::Builder::new()
        .name("crash-watch".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                match child.try_wait() {
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        tracing::error!(%status, "external crash monitor stopped");
                        break;
                    }
                    Err(error) => {
                        tracing::error!(%error, "checking crash monitor");
                        break;
                    }
                }
            }
        })?;
    Ok(crate::Guard {
        _handler: handler,
        client,
    })
}

struct Writer {
    path: PathBuf,
    connected: Arc<AtomicBool>,
    captured: Arc<OnceLock<Result<(), String>>>,
    clean: Arc<AtomicBool>,
}

impl minidumper::ServerHandler for Writer {
    fn create_minidump_file(&self) -> std::io::Result<(File, PathBuf)> {
        // The client waits for the capture acknowledgement. Close the
        // transport even if the platform dump writer wedges.
        std::thread::Builder::new()
            .name("dump-timeout".into())
            .spawn(|| {
                std::thread::sleep(Duration::from_secs(30));
                // The monitor cannot safely unwind an unresponsive platform writer.
                std::process::exit(1);
            })?;
        Ok((super::new_file(&self.path)?, self.path.clone()))
    }

    fn on_minidump_created(
        &self,
        result: Result<minidumper::MinidumpBinary, minidumper::Error>,
    ) -> LoopAction {
        let _first = self
            .captured
            .set(result.map(|_| ()).map_err(|error| format!("{error:?}")));
        LoopAction::Exit
    }

    fn on_client_connected(&self, _: usize) -> LoopAction {
        self.connected.store(true, Ordering::Release);
        LoopAction::Continue
    }

    fn on_client_disconnected(&self, _: usize) -> LoopAction {
        LoopAction::Exit
    }

    fn on_message(&self, _: u32, _: Vec<u8>) {
        self.clean.store(true, Ordering::Release);
    }
}

pub(super) fn serve(role: &str) -> Result<()> {
    let mut args = std::env::args().skip(2);
    let pid: u32 = args.next().context("missing pid")?.parse()?;
    let parent: usize = args.next().context("missing address")?.parse()?;
    let root = folder()?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("deck-").rand_bytes(20);
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::PermissionsExt as _;
        builder
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?
    };
    #[cfg(windows)]
    let private = {
        // AF_UNIX paths have only 107 UTF-8 bytes. TMP can point deep
        // inside a checkout, so use the per-user root when it won't fit.
        let directory = builder.tempdir()?;
        if directory.path().join("monitor").as_os_str().len() > 107 {
            builder
                .tempdir_in(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?)?
        } else {
            directory
        }
    };
    let socket = private.path().join("monitor");
    let mut server = Server::with_name(SocketName::Path(&socket))?;
    let connected = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let captured = Arc::new(OnceLock::new());
    let path = root.join(format!(
        "{}-{role}-{pid}.partial",
        jiff::Timestamp::now().as_nanosecond()
    ));
    let clean = Arc::new(AtomicBool::new(false));
    let writer = Writer {
        clean: clean.clone(),
        path: path.clone(),
        connected: connected.clone(),
        captured: captured.clone(),
    };
    let stop = shutdown.clone();
    let ready = connected.clone();
    std::thread::Builder::new()
        .name("connect-timeout".into())
        .spawn(move || {
            std::thread::sleep(START);
            if !ready.load(Ordering::Acquire) {
                stop.store(true, Ordering::Release);
            }
        })?;
    writeln!(std::io::stdout(), "{}", socket.display())?;
    server.run(Box::new(writer), &shutdown, None)?;
    drop(server);
    if let Some(Err(error)) = captured.get() {
        report(&root, role, pid, "Native crash (dump failed)", error)?;
        if path.try_exists()? {
            std::fs::remove_file(path)?;
        }
    } else if captured.get().is_some() {
        // Publish the raw dump before opening any symbol files. Even if
        // unwinding fails or times out the original evidence survives.
        let report = super::Report::new(&root, role, pid, "Native crash");
        let dump = report.base.with_extension("dmp");
        std::fs::rename(path, &dump)?;
        report.publish("Waiting for stack analysis")?;
        let details = stack::describe(&dump, parent)
            .unwrap_or_else(|error| format!("Stack unavailable: {error:#}"));
        report.publish(&format!("Stack\n{details}"))?;
    } else if connected.load(Ordering::Acquire) && !clean.load(Ordering::Acquire) {
        // The host fuzz harness forcibly stops every disposable host.
        #[cfg(feature = "test-support")]
        if role == "host" && std::env::var_os("DECK_TEST_REPORTS").is_some() {
            return Ok(());
        }
        report(
            &root,
            role,
            pid,
            "Unexpected exit",
            "Monitor disconnected without a clean exit or a complete dump.",
        )?;
    }
    Ok(())
}
