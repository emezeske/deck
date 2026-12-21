//! A terminal surface: a program in a PTY, emulated by `alacritty_terminal`
//! on the host, so every attached client sees the same screen and a client
//! attaching late gets it at once.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape as AlacrittyCursorShape, NamedColor, Processor,
};
use anyhow::Context as _;
use deck_protocol::{Cell, Cursor, CursorShape, Grid, Key, Rgb, Style, SurfaceIcon, SurfaceInfo};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::keys;
use crate::state::SAVED_LINES;
use crate::surface::{Notifier, ScrollPlace, Surface, SurfaceEvent, clamp_size};
use deck_protocol::palette;

const INITIAL_ROWS: u16 = 24;
const INITIAL_COLUMNS: u16 = 80;

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

pub(crate) struct TerminalSurface {
    info: SurfaceInfo,
    /// The title the program set, which replaces the one it started with.
    title: Arc<Mutex<Option<String>>>,
    term: Arc<Mutex<Term<Responder>>>,
    writer: SharedWriter,
    /// `None` once the program has exited and the PTY is closed.
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    /// Ends the program; the waiter thread owns the program itself.
    stop: std::sync::mpsc::Sender<()>,
    /// Whether the output changed since it was last saved.
    unsaved: Arc<AtomicBool>,
}

/// Receives the emulator's events. The ones that matter are its replies to
/// a program's queries (cursor position, device attributes), which full
/// screen programs wait for: they go straight back into the PTY.
struct Responder {
    writer: SharedWriter,
    title: Arc<Mutex<Option<String>>>,
    codex: Option<Notifier>,
    thread_seen: AtomicBool,
}

impl EventListener for Responder {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
                if let Err(error) = writer
                    .write_all(text.as_bytes())
                    .and_then(|()| writer.flush())
                {
                    tracing::warn!(%error, "could not answer a terminal query");
                }
            }
            Event::Title(mut title) => {
                if let Some(notifier) = &self.codex
                    && let Some((label, prefix)) = crate::agents::codex_title(&title)
                {
                    // Only the initial thread belongs to the launch. Later
                    // title changes (including /new) must not replace it.
                    if !self.thread_seen.swap(true, Ordering::Relaxed)
                        && notifier
                            .events
                            .send(SurfaceEvent::CodexThread(
                                notifier.surface,
                                prefix.to_owned(),
                            ))
                            .is_err()
                    {
                        tracing::debug!("Codex title after the host stopped");
                    }
                    title.truncate(label.len());
                }
                *self.title.lock().unwrap_or_else(PoisonError::into_inner) = Some(title);
            }
            Event::ResetTitle => {
                *self.title.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
            _ => {}
        }
    }
}

impl TerminalSurface {
    pub(super) fn wait_for_exit(&self) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while self
            .master
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "terminal process failed to exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(())
    }

    /// Starts a program in `info.directory`. `restored_output`, the output
    /// saved before a restart, is shown above what the program prints now.
    pub(crate) fn spawn(
        info: SurfaceInfo,
        program: Option<&str>,
        arguments: &[String],
        restored_output: Option<&str>,
        notifier: Notifier,
        project: Option<&deck_protocol::control::Project>,
    ) -> anyhow::Result<Arc<Self>> {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: INITIAL_ROWS,
                cols: INITIAL_COLUMNS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("opening a PTY")?;
        let program = match program {
            Some(program) => program.to_owned(),
            None => default_shell()?,
        };
        let (executable, prefix) = resolve_program(&program);
        // Checked here for a message the owner can act on: portable-pty's
        // own names the program and then prints the whole PATH. The client
        // shows this error. Windows finds programs its own way
        // (`resolve_program`).
        if !cfg!(windows) {
            let path = crate::platform::surface_path()
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os("PATH"))
                .unwrap_or_default();
            if let Err(reason) = find_program(&executable, &path, &info.directory) {
                anyhow::bail!("could not start {program}: {reason}");
            }
        }
        let mut command = CommandBuilder::new(&executable);
        command.args(prefix);
        if arguments.is_empty() {
            command.args(interactive_options(&program));
        } else {
            command.args(arguments);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        // Also where portable-pty looks the program up. A Deck-launched
        // session always calls the CLI installed beside this host.
        let (path, state) = crate::workbench::environment()?;
        command.env("PATH", path);
        command.env("DECK_DOCS", state.join("docs"));
        command.env("DECK_STATE_DIR", state);
        command.env("DECK_MACHINE", deck_protocol::paths::machine_name());
        command.env("DECK_SESSION_ID", info.id.0.to_string());
        if let Some(project) = project {
            command.env("DECK_PROJECT", &project.id);
            command.env("DECK_WORKTREE", &project.worktree);
        } else {
            command.env_remove("DECK_PROJECT");
            command.env_remove("DECK_WORKTREE");
        }
        command.cwd(&info.directory);
        let child = pty
            .slave
            .spawn_command(command)
            .with_context(|| format!("starting {program}"))?;
        #[cfg(test)]
        test_only::record_child(child.as_ref());
        // From here until the waiter thread takes it, any failure ends and
        // reaps the program, rather than leaving it running with nobody to
        // stop it or wait for it.
        let child = ChildGuard(Some(child));
        // The slave end belongs to the child now; holding it here would keep
        // the PTY open after the child exits, so the reader never saw EOF.
        drop(pty.slave);
        #[cfg(test)]
        test_only::fail_at("reader")?;
        let reader = pty.master.try_clone_reader().context("reading the PTY")?;
        let writer: SharedWriter = Arc::new(Mutex::new(
            pty.master.take_writer().context("writing the PTY")?,
        ));
        let title = Arc::new(Mutex::new(None));
        let term = Arc::new(Mutex::new(Term::new(
            Config::default(),
            &TermSize::new(usize::from(INITIAL_COLUMNS), usize::from(INITIAL_ROWS)),
            Responder {
                writer: Arc::clone(&writer),
                title: Arc::clone(&title),
                codex: (info.icon == SurfaceIcon::Codex).then(|| notifier.clone()),
                thread_seen: AtomicBool::new(false),
            },
        )));
        if let Some(text) = restored_output {
            let mut term = term.lock().unwrap_or_else(PoisonError::into_inner);
            let mut processor: Processor = Processor::new();
            processor.advance(&mut *term, replay_text(text).as_bytes());
            if cfg!(windows) {
                leave_screen_to_conpty(&mut term);
            }
        }
        let unsaved = Arc::new(AtomicBool::new(false));
        let master = Arc::new(Mutex::new(Some(pty.master)));
        let (stop, requests) = std::sync::mpsc::channel();
        let surface = Arc::new(Self {
            info,
            title,
            term: Arc::clone(&term),
            writer,
            master: Arc::clone(&master),
            stop,
            unsaved: Arc::clone(&unsaved),
        });
        let surface_id = notifier.surface;
        // The guard moves into the waiter's closure: a thread that fails to
        // start drops its closure unrun, and with it the guard, which then
        // ends and reaps the program.
        start_thread(
            "waiter thread",
            format!("terminal-{}-waiter", surface_id.0),
            move || wait_for_exit(child.release(), &master, surface_id, &requests),
        )
        .context("starting the terminal's waiter thread")?;
        // Last, so a surface that fails to start never reports an exit from
        // its reader. If it fails, the program is ended; the waiter, already
        // running, reaps it.
        if let Err(error) = start_thread(
            "reader thread",
            format!("terminal-{}", surface_id.0),
            move || read_output(reader, &term, &unsaved, &notifier),
        ) {
            surface.close();
            return Err(error).context("starting the terminal's reader thread");
        }
        Ok(surface)
    }

    fn lock_term(&self) -> std::sync::MutexGuard<'_, Term<Responder>> {
        self.term.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        writer.write_all(bytes).context("writing to the terminal")?;
        writer.flush().context("writing to the terminal")
    }
}

// Use the shell's line editor. Sending setup commands through the PTY could
// put them in history or type into a program launched by a startup script.
fn interactive_options(program: &str) -> &'static [&'static str] {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "powershell" | "pwsh" => &["-NoExit", "-Command", "Set-PSReadLineOption -EditMode Vi"],
        "bash" | "zsh" => &["-o", "vi"],
        _ => &[],
    }
}

fn default_shell() -> anyhow::Result<String> {
    if cfg!(windows) {
        return Ok("powershell.exe".to_owned());
    }
    std::env::var("SHELL").context("SHELL is not set, so there is no default shell to start")
}

/// The executable to start for a program name, and the arguments that go
/// before the program's own.
///
/// On Windows a bare name is looked up the way cmd.exe does: in each PATH
/// folder, with each PATHEXT extension in order. Left to portable-pty, an
/// npm-installed CLI resolves to the extensionless shell script npm writes
/// for Git Bash, which Windows cannot run, instead of its `.cmd`. A `.cmd`
/// or `.bat` runs through cmd.exe, which is the only way to run one.
pub(crate) fn resolve_program(program: &str) -> (String, Vec<String>) {
    if !cfg!(windows) {
        return (program.to_owned(), Vec::new());
    }
    let resolved = find_on_windows_path(program).unwrap_or_else(|| program.into());
    let is_batch = resolved.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    });
    let resolved = resolved.to_string_lossy().into_owned();
    if is_batch {
        // /d skips AutoRun commands, which could print into the terminal.
        // Start the command with @ so cmd.exe leaves a quoted script path
        // intact even when another argument (such as the prompt) is quoted.
        return (
            "cmd.exe".to_owned(),
            vec!["/d".to_owned(), "/c".to_owned(), "@".to_owned(), resolved],
        );
    }
    (resolved, Vec::new())
}

/// Whether portable-pty will find `program` as a file, by its own rules
/// (`CommandBuilder::search_path`), which are not a shell's: an absolute
/// path is used as given, one starting with `.` or `..` is taken from
/// `directory` (the surface's folder, not the host's), and anything else,
/// even with a slash in it, is looked for in each of `path`'s folders, a
/// relative folder also taken from `directory`. The error says why not, in
/// words for the owner.
fn find_program(
    program: &str,
    path: &std::ffi::OsStr,
    directory: &str,
) -> Result<(), &'static str> {
    let program_path = std::path::Path::new(program);
    let directory = std::path::Path::new(directory);
    if program_path.is_absolute() {
        return program_path
            .is_file()
            .then_some(())
            .ok_or("there is no such file");
    }
    if matches!(
        program_path.components().next(),
        Some(std::path::Component::CurDir | std::path::Component::ParentDir)
    ) {
        return directory
            .join(program_path)
            .is_file()
            .then_some(())
            .ok_or("there is no such file in the tab's folder");
    }
    std::env::split_paths(path)
        .any(|folder| directory.join(folder).join(program_path).is_file())
        .then_some(())
        .ok_or("it was not found on the PATH")
}

fn find_on_windows_path(program: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(program);
    // A path, or a name that already has an extension, is used as given.
    if path.components().count() > 1 || path.extension().is_some() {
        return None;
    }
    let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let folders = std::env::var_os("PATH")?;
    std::env::split_paths(&folders).find_map(|folder| {
        extensions
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| folder.join(format!("{program}{extension}")))
            .find(|candidate| candidate.is_file())
    })
}

/// The default shell's name, for its tab: `PowerShell` on Windows, else the
/// last part of `SHELL` (`zsh`, `bash`).
pub(crate) fn default_shell_name() -> String {
    if cfg!(windows) {
        return "PowerShell".to_owned();
    }
    std::env::var("SHELL")
        .ok()
        .and_then(|shell| {
            std::path::Path::new(&shell)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "Shell".to_owned())
}

/// The tab's text, beside the icon that already says which program runs:
/// the program's own title when it says something, else `fallback` (the
/// shell's name, or nothing for an agent).
///
/// Agents begin their titles with a status symbol (a spinner while they
/// work), which is kept. Their name is dropped, since the icon shows it
/// (Claude Code's idle title is its name), and so are an executable's path
/// (Windows sets one as every console program's title) and the folder's
/// name (Codex titles itself `<task> | <folder>`, or the folder alone).
fn tab_title(
    fallback: &str,
    agent_name: Option<&str>,
    program_title: &str,
    directory: &str,
) -> String {
    let program_title = program_title.trim();
    if !is_meaningful_title(program_title) {
        return fallback.to_owned();
    }
    let status_end = program_title
        .find(char::is_alphanumeric)
        .unwrap_or(program_title.len());
    let (status, text) = program_title.split_at(status_end);
    let (status, mut text) = (status.trim(), text.trim().to_owned());
    // Claude Code marks an idle session with U+2733, which only repeats its
    // icon; the marks that replace it while it works are kept.
    let status = if status == "\u{2733}" { "" } else { status };
    if let Some(name) = agent_name
        && text.to_lowercase().starts_with(&name.to_lowercase())
    {
        text = text[name.len()..]
            .trim_start_matches([':', '-', ' '])
            .to_owned();
    }
    if let Some(folder) = std::path::Path::new(directory).file_name() {
        let folder = folder.to_string_lossy();
        if text == folder {
            text.clear();
        } else if let Some(rest) = text.strip_suffix(folder.as_ref())
            && let Some(rest) = rest.trim_end().strip_suffix('|')
        {
            text = rest.trim_end().to_owned();
        }
    }
    let text = if text.is_empty() { fallback } else { &text };
    [status, text]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a title a program set says something, rather than being the path
/// of an executable, which Windows sets as every console program's title.
fn is_meaningful_title(title: &str) -> bool {
    let title = title.trim();
    if title.is_empty() {
        return false;
    }
    let path_like = title.contains(['\\', '/']) && !title.contains(' ');
    let executable = std::path::Path::new(title)
        .extension()
        .is_some_and(|extension| {
            ["exe", "cmd", "bat", "com"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
    !(path_like || executable)
}

/// A started program not yet handed to its waiter thread. Dropped while it
/// still holds the program (a spawn that failed partway), it kills the
/// program and reaps it, so nothing is left running or a zombie.
struct ChildGuard(Option<Box<dyn Child + Send + Sync>>);

impl ChildGuard {
    /// The program, for the waiter, which reaps it from here on.
    fn release(mut self) -> Box<dyn Child + Send + Sync> {
        self.0
            .take()
            .expect("a guard is released once, by the waiter that owns it")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if let Err(error) = child.kill() {
            tracing::warn!(%error, "could not end a terminal program whose surface failed to start");
        }
        crate::surface::reap(child.as_mut());
    }
}

/// Starts a named thread. `step` names it for the tests, which can make
/// the start fail the way `std::thread::Builder::spawn` does: dropping `f`
/// without running it.
fn start_thread<F: FnOnce() + Send + 'static>(
    step: &'static str,
    name: String,
    f: F,
) -> std::io::Result<()> {
    #[cfg(test)]
    if test_only::fails(step) {
        drop(f);
        return Err(std::io::Error::other(format!("{step} failed (test)")));
    }
    #[cfg(not(test))]
    let _ = step;
    std::thread::Builder::new().name(name).spawn(f).map(drop)
}

/// Hooks for the tests of a spawn that fails partway, compiled only into
/// tests: which step fails, and the child process that started.
#[cfg(test)]
mod test_only {
    use std::cell::Cell;

    thread_local! {
        pub(super) static FAILING_STEP: Cell<Option<&'static str>> = const { Cell::new(None) };
        pub(super) static CHILD_PID: Cell<Option<u32>> = const { Cell::new(None) };
    }

    pub(super) fn fails(step: &str) -> bool {
        FAILING_STEP.get() == Some(step)
    }

    pub(super) fn fail_at(step: &'static str) -> anyhow::Result<()> {
        if fails(step) {
            anyhow::bail!("{step} failed (test)");
        }
        Ok(())
    }

    pub(super) fn record_child(child: &dyn portable_pty::Child) {
        CHILD_PID.set(child.process_id());
    }
}

/// Waits for the program to exit, then closes the PTY. On Windows the
/// reader never sees the end of output otherwise: `ConPTY` keeps its output
/// pipe open after the program exits, until the pseudoconsole itself is
/// closed, which dropping the master does. On Unix portable-pty's cloned
/// killer only sends SIGHUP, which the child can ignore. Only the waiter
/// can safely escalate through `Child::kill` before the PID is reaped.
fn wait_for_exit(
    mut child: Box<dyn Child + Send + Sync>,
    master: &Mutex<Option<Box<dyn MasterPty + Send>>>,
    surface: deck_protocol::SurfaceId,
    requests: &std::sync::mpsc::Receiver<()>,
) {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                tracing::info!(surface = surface.0, ?status, "terminal program exited");
                break;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(surface = surface.0, %error, "could not wait for the terminal program");
                break;
            }
        }
        if matches!(
            requests.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            continue;
        }
        if let Err(error) = child.kill() {
            tracing::warn!(%error, "could not end the terminal's program");
        }
        crate::surface::reap(child.as_mut());
        break;
    }
    drop(master.lock().unwrap_or_else(PoisonError::into_inner).take());
}

/// Feeds the program's output to the emulator until the program exits.
fn read_output(
    mut reader: Box<dyn Read + Send>,
    term: &Mutex<Term<Responder>>,
    unsaved: &AtomicBool,
    notifier: &Notifier,
) {
    let mut processor: Processor = Processor::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                let mut term = term.lock().unwrap_or_else(PoisonError::into_inner);
                processor.advance(&mut *term, &chunk[..count]);
                drop(term);
                unsaved.store(true, Ordering::Relaxed);
                notifier.changed();
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                tracing::info!(surface = notifier.surface.0, %error, "terminal output ended");
                break;
            }
        }
    }
    notifier.exited();
}

impl Surface for TerminalSurface {
    fn info(&self) -> SurfaceInfo {
        let mut info = self.info.clone();
        if let Some(program_title) = self
            .title
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let agent_name = match self.info.icon {
                SurfaceIcon::ClaudeCode => Some("Claude Code"),
                SurfaceIcon::Codex => Some("Codex"),
                SurfaceIcon::Terminal
                | SurfaceIcon::Neovim
                | SurfaceIcon::Git
                | SurfaceIcon::Markdown
                | SurfaceIcon::Output
                | SurfaceIcon::Files
                | SurfaceIcon::Subagent => None,
            };
            info.title = tab_title(
                &self.info.title,
                agent_name,
                program_title,
                &self.info.directory,
            );
        }
        info
    }

    fn snapshot(&self) -> Grid {
        live_grid(&self.lock_term())
    }

    fn snapshot_scrolled(&self, place: &mut ScrollPlace) -> Grid {
        let term = self.lock_term();
        match place.settle(term.grid().history_size()) {
            0 => live_grid(&term),
            offset => history_grid(&term, offset),
        }
    }

    fn key(&self, key: &Key) -> anyhow::Result<()> {
        let application_cursor = self.lock_term().mode().contains(TermMode::APP_CURSOR);
        let Some(bytes) = keys::terminal_bytes(key, application_cursor) else {
            return Ok(());
        };
        self.write(&bytes)
    }

    fn wheel(&self, lines: i32, row: u16, column: u16) -> anyhow::Result<bool> {
        let (mode, row, column) = {
            let term = self.lock_term();
            (
                *term.mode(),
                usize::from(row).min(term.screen_lines() - 1),
                usize::from(column).min(term.columns() - 1),
            )
        };
        let Some(report) = wheel_report(mode, lines, row, column) else {
            return Ok(false);
        };
        self.write(&report)?;
        Ok(true)
    }

    fn paste(&self, text: &str) -> anyhow::Result<()> {
        let bracketed = self.lock_term().mode().contains(TermMode::BRACKETED_PASTE);
        self.write(paste_text(text, bracketed).as_bytes())
    }

    fn resize(&self, rows: u16, columns: u16) -> anyhow::Result<()> {
        let (rows, columns) = clamp_size(rows, columns);
        {
            let mut term = self.lock_term();
            let pulled = lines_pulled_from_history(&term, usize::from(rows));
            term.resize(TermSize::new(usize::from(columns), usize::from(rows)));
            if cfg!(windows) {
                return_lines_to_history(&mut term, pulled);
            }
        }
        let master = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        // A program that has exited keeps its last screen at its last size.
        let Some(master) = master.as_ref() else {
            return Ok(());
        };
        master
            .resize(PtySize {
                rows,
                cols: columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("resizing the PTY")
    }

    fn close(&self) {
        // Disconnected means the waiter already observed an exit.
        let _exited = self.stop.send(()).is_err();
    }

    fn unsaved_output(&self) -> Option<String> {
        if !self.unsaved.swap(false, Ordering::Relaxed) {
            return None;
        }
        Some(output_text(&self.lock_term()))
    }
}

fn paste_text(text: &str, bracketed: bool) -> String {
    // A pasted newline is a carriage return to a terminal program.
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return text;
    }
    // The end marker inside the text would end the paste early and run
    // the rest as typed input. Leave a space so the fragments on either
    // side cannot join into a new end marker.
    let text = text.replace("\x1b[201~", " ");
    format!("\x1b[200~{text}\x1b[201~")
}

// Neither selection nor plain-text replay may reveal concealed text.
fn visible_char(cell: &alacritty_terminal::term::cell::Cell) -> char {
    if cell.flags.contains(Flags::HIDDEN) {
        ' '
    } else {
        cell.c
    }
}

/// The terminal's scrollback and screen as plain text: its last
/// `SAVED_LINES` rows, without trailing blank space. A row the terminal
/// wrapped because the line ran past its width is joined to the next one,
/// so the text is saved as the lines the program printed: replayed at
/// another width, it wraps there rather than breaking where it once did.
fn output_text<T: alacritty_terminal::event::EventListener>(term: &Term<T>) -> String {
    let grid = term.grid();
    let last = grid.bottommost_line().0;
    let saved = i32::try_from(SAVED_LINES).unwrap_or(i32::MAX);
    let first = grid.topmost_line().0.max(last - saved + 1);
    let mut lines: Vec<String> = Vec::new();
    let mut continues = false;
    for line in first..=last {
        let row = &grid[Line(line)];
        let text: String = (0..grid.columns())
            .map(|column| &row[Column(column)])
            .filter(|cell| {
                !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            })
            .map(visible_char)
            .collect();
        // Set on the last cell of a row that wrapped into the next.
        let wraps = grid.columns() > 0
            && row[Column(grid.columns() - 1)]
                .flags
                .contains(Flags::WRAPLINE);
        let text = if wraps {
            text
        } else {
            text.trim_end().to_owned()
        };
        match lines.last_mut() {
            Some(previous) if continues => previous.push_str(&text),
            _ => lines.push(text),
        }
        continues = wraps;
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// The line that separates restored output from what the program prints
/// after a restart.
const RESTORED_MARKER: &str = "[restored after a restart]";

/// What a terminal is first fed after a restart: its saved output, then the
/// marker, dimmed. Saved output is plain text, so the marker lines of
/// earlier restarts it holds are dimmed again here; they would otherwise
/// come back looking like the program's own output. A restart whose output
/// repeats the one before it exactly (a shell that only printed its banner
/// and prompt) is left out, so a terminal restarted often while idle does
/// not fill with copies.
fn replay_text(saved: &str) -> String {
    let dimmed_marker = format!("\x1b[2m{RESTORED_MARKER}\x1b[0m");
    let mut segments: Vec<Vec<&str>> = vec![Vec::new()];
    for line in saved.split('\n') {
        if line == RESTORED_MARKER {
            segments.push(Vec::new());
        } else if let Some(segment) = segments.last_mut() {
            segment.push(line);
        }
    }
    let mut replay: Vec<&str> = Vec::new();
    let mut previous_restart: Option<&Vec<&str>> = None;
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            if previous_restart == Some(segment) {
                continue;
            }
            previous_restart = Some(segment);
            replay.push(&dimmed_marker);
        }
        replay.extend(segment);
    }
    replay.push(&dimmed_marker);
    // Plain text, so a line feed alone would not return the cursor.
    format!("{}\r\n", replay.join("\r\n"))
}

// ConPTY, the PTY on Windows, takes the whole visible screen for its own:
// at every resize it repaints it from its buffer, which holds only what the
// program printed, and so wipes anything else on the screen. Replayed output
// is therefore kept in the scrollback there, never on the screen.

/// Moves everything on the screen into the scrollback and puts the cursor
/// at the top, so the program starts on a screen that is all its own.
fn leave_screen_to_conpty<T: alacritty_terminal::event::EventListener>(term: &mut Term<T>) {
    let mut processor: Processor = Processor::new();
    processor.advance(term, b"\x1b[2J\x1b[H");
}

/// How many scrollback lines growing the screen to `rows` brings onto it:
/// alacritty fills new rows from the scrollback first.
fn lines_pulled_from_history<T>(term: &Term<T>, rows: usize) -> usize {
    rows.saturating_sub(term.screen_lines())
        .min(term.grid().history_size())
}

/// Sends lines a resize brought onto the screen back into the scrollback,
/// and the cursor back up with them, so the screen again holds only what
/// the program drew, as the repaint of `ConPTY` expects.
fn return_lines_to_history<T: alacritty_terminal::event::EventListener>(
    term: &mut Term<T>,
    lines: usize,
) {
    if lines == 0 {
        return;
    }
    let mut processor: Processor = Processor::new();
    processor.advance(term, format!("\x1b[{lines}S\x1b[{lines}A").as_bytes());
}

/// The live screen, with its cursor.
fn live_grid<T: alacritty_terminal::event::EventListener>(term: &Term<T>) -> Grid {
    let content = term.renderable_content();
    let rows = u16::try_from(term.screen_lines()).unwrap_or(u16::MAX);
    let columns = u16::try_from(term.columns()).unwrap_or(u16::MAX);
    let mut grid = Grid::blank(rows, columns, palette::FOREGROUND, palette::BACKGROUND);
    let display_offset = i64::try_from(content.display_offset).unwrap_or(0);
    for indexed in content.display_iter {
        let row = i64::from(indexed.point.line.0) + display_offset;
        let (Ok(row), column) = (usize::try_from(row), indexed.point.column.0) else {
            continue;
        };
        let Some(target) = grid.cells.get_mut(row * usize::from(columns) + column) else {
            continue;
        };
        *target = convert_cell(indexed.cell, content.colors);
        record_link(&mut grid, row * usize::from(columns) + column, indexed.cell);
    }
    let cursor = content.cursor;
    grid.cursor = cursor_shape(cursor.shape).and_then(|shape| {
        let row = i64::from(cursor.point.line.0) + display_offset;
        Some(Cursor {
            row: u16::try_from(row).ok()?,
            column: u16::try_from(cursor.point.column.0).ok()?,
            shape,
        })
    });
    grid
}

/// The screen `offset` lines up into the scrollback, without a cursor.
///
/// Read from the grid's history by line rather than by moving the
/// emulator's own display offset, which every client shares: each client
/// has its own place in the scrollback.
fn history_grid<T>(term: &Term<T>, offset: usize) -> Grid {
    let rows = term.screen_lines();
    let columns = term.columns();
    let offset = offset.min(term.grid().history_size());
    let mut grid = Grid::blank(
        u16::try_from(rows).unwrap_or(u16::MAX),
        u16::try_from(columns).unwrap_or(u16::MAX),
        palette::FOREGROUND,
        palette::BACKGROUND,
    );
    let colors = term.colors();
    for row in 0..rows {
        // Negative lines are the history, -1 the newest of it.
        let (Ok(row_line), Ok(offset_lines)) = (i32::try_from(row), i32::try_from(offset)) else {
            break;
        };
        let line = &term.grid()[Line(row_line - offset_lines)];
        for column in 0..columns {
            if let Some(target) = grid.cells.get_mut(row * columns + column) {
                *target = convert_cell(&line[Column(column)], colors);
                record_link(&mut grid, row * columns + column, &line[Column(column)]);
            }
        }
    }
    grid
}

fn record_link(grid: &mut Grid, index: usize, cell: &alacritty_terminal::term::cell::Cell) {
    let Some(link) = cell.hyperlink() else { return };
    if cell.flags.contains(Flags::HIDDEN) || link.uri().len() > 4096 {
        return;
    }
    if let Some(last) = grid.links.last_mut()
        && last.cells.end == index
        && last.uri == link.uri()
    {
        last.cells.end += 1;
    } else if grid.links.len() < 1024 {
        grid.links.push(deck_protocol::Hyperlink {
            cells: index..index + 1,
            uri: link.uri().into(),
        });
    }
}

fn cursor_shape(shape: AlacrittyCursorShape) -> Option<CursorShape> {
    match shape {
        AlacrittyCursorShape::Block | AlacrittyCursorShape::HollowBlock => Some(CursorShape::Block),
        AlacrittyCursorShape::Beam => Some(CursorShape::Bar),
        AlacrittyCursorShape::Underline => Some(CursorShape::Underline),
        AlacrittyCursorShape::Hidden => None,
    }
}

fn convert_cell(
    cell: &alacritty_terminal::term::cell::Cell,
    colors: &alacritty_terminal::term::color::Colors,
) -> Cell {
    let mut foreground = resolve(cell.fg, colors);
    let mut background = resolve(cell.bg, colors);
    if cell.flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut foreground, &mut background);
    }
    if cell.flags.contains(Flags::DIM) {
        foreground = palette::dim(foreground);
    }
    if cell.flags.contains(Flags::HIDDEN) {
        foreground = background;
    }
    let mut style = Style::empty();
    for (flag, bit) in [
        (Flags::BOLD, Style::BOLD),
        (Flags::ITALIC, Style::ITALIC),
        (Flags::ALL_UNDERLINES, Style::UNDERLINE),
        (Flags::STRIKEOUT, Style::STRIKETHROUGH),
        (Flags::WIDE_CHAR_SPACER, Style::WIDE_SPACER),
        (Flags::WRAPLINE, Style::WRAPPED),
        (Flags::LEADING_WIDE_CHAR_SPACER, Style::WRAP_PADDING),
    ] {
        if cell.flags.intersects(flag) {
            style = style.with(bit);
        }
    }
    Cell {
        text: visible_char(cell),
        foreground,
        background,
        style,
    }
}

fn resolve(color: Color, colors: &alacritty_terminal::term::color::Colors) -> Rgb {
    let from_alacritty = |rgb: alacritty_terminal::vte::ansi::Rgb| Rgb::new(rgb.r, rgb.g, rgb.b);
    match color {
        Color::Spec(rgb) => from_alacritty(rgb),
        Color::Indexed(index) => {
            colors[usize::from(index)].map_or_else(|| palette::indexed(index), from_alacritty)
        }
        Color::Named(name) => {
            if let Some(rgb) = colors[name] {
                return from_alacritty(rgb);
            }
            match name {
                NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::Cursor => {
                    palette::FOREGROUND
                }
                NamedColor::Background => palette::BACKGROUND,
                NamedColor::DimForeground => palette::dim(palette::FOREGROUND),
                _ => {
                    let index = name as usize;
                    if index < 16 {
                        palette::indexed(u8::try_from(index).unwrap_or(0))
                    } else {
                        // The Dim colors follow the 16 ANSI ones in order,
                        // after Foreground, Background and Cursor.
                        let ansi = index.saturating_sub(NamedColor::DimBlack as usize);
                        palette::dim(palette::indexed(u8::try_from(ansi % 8).unwrap_or(0)))
                    }
                }
            }
        }
    }
}

fn wheel_report(mode: TermMode, lines: i32, row: usize, column: usize) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let button = if lines > 0 { 64u8 } else { 65 };
    let report = if mode.contains(TermMode::SGR_MOUSE) {
        format!("\x1b[<{button};{};{}M", column + 1, row + 1).into_bytes()
    } else {
        let mut bytes = vec![27, b'[', b'M', button + 32];
        for value in [column, row] {
            let value = u32::try_from(value).ok()?.saturating_add(33);
            if mode.contains(TermMode::UTF8_MOUSE) {
                bytes.extend_from_slice(
                    char::from_u32(value.min(2047))?
                        .encode_utf8(&mut [0; 4])
                        .as_bytes(),
                );
            } else {
                bytes.push(u8::try_from(value).unwrap_or(u8::MAX));
            }
        }
        bytes
    };
    Some(report.repeat(usize::try_from(lines.unsigned_abs().div_ceil(3)).ok()?))
}

#[cfg(test)]
mod tests {
    #[test]
    fn vi_options_follow_the_interactive_shell() {
        for program in [r"C:\Windows\PowerShell.EXE", "pwsh", "/opt/powershell/pwsh"] {
            assert_eq!(
                interactive_options(program),
                ["-NoExit", "-Command", "Set-PSReadLineOption -EditMode Vi"]
            );
        }
        for program in ["/bin/zsh", "/usr/bin/bash", "bash.exe"] {
            assert_eq!(interactive_options(program), ["-o", "vi"]);
        }
        for program in ["sh", "cargo", "nvim", "cmd.exe", "my-bash"] {
            assert_eq!(interactive_options(program), &[] as &[&str]);
        }
    }

    #[test]
    fn wheel_only_reports_to_programs_that_requested_tracking() {
        let mode = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        assert_eq!(wheel_report(mode, 3, 1, 2).unwrap(), b"\x1b[<64;3;2M");
        assert_eq!(
            wheel_report(mode, -6, 1, 2).unwrap(),
            b"\x1b[<65;3;2M\x1b[<65;3;2M"
        );
        assert_eq!(
            wheel_report(TermMode::MOUSE_REPORT_CLICK, -1, 0, 0).unwrap(),
            b"\x1b[Ma!!"
        );
        assert!(wheel_report(TermMode::SGR_MOUSE, 1, 0, 0).is_none());
    }
    use super::*;

    #[test]
    fn executable_paths_are_not_titles() {
        assert!(!is_meaningful_title(
            r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe"
        ));
        assert!(!is_meaningful_title(
            r"C:\Users\someone\.local\bin\claude.EXE"
        ));
        assert!(!is_meaningful_title("/usr/bin/zsh"));
        assert!(!is_meaningful_title("  "));
        assert!(is_meaningful_title("\u{2733} Claude Code"));
        assert!(is_meaningful_title("Fix the login bug"));
    }

    #[test]
    fn tab_title_keeps_only_titles_that_say_something() {
        let folder = if cfg!(windows) {
            r"C:\code\deck"
        } else {
            "/code/deck"
        };
        let codex = |title| tab_title("", Some("Codex"), title, folder);
        let claude = |title| tab_title("", Some("Claude Code"), title, folder);
        assert_eq!(codex("deck"), "");
        assert_eq!(codex("\u{2803} deck"), "\u{2803}");
        assert_eq!(codex("Test the setup | deck"), "Test the setup");
        assert_eq!(claude("\u{2733} Claude Code"), "");
        assert_eq!(claude("\u{2733} Testing 1 2 3"), "Testing 1 2 3");
        assert_eq!(claude("\u{2810} Testing 1 2 3"), "\u{2810} Testing 1 2 3");
        assert_eq!(
            tab_title(
                "PowerShell",
                None,
                r"C:\WINDOWS\System32\powershell.exe",
                folder
            ),
            "PowerShell"
        );
        assert_eq!(
            tab_title("zsh", None, "vim notes.txt", folder),
            "vim notes.txt"
        );
    }

    /// A terminal `columns` wide that has been fed `bytes`.
    fn fed_term(columns: usize, bytes: &str) -> Term<alacritty_terminal::event::VoidListener> {
        let mut term = Term::new(
            Config::default(),
            &TermSize::new(columns, 5),
            alacritty_terminal::event::VoidListener,
        );
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, bytes.as_bytes());
        term
    }

    /// Whether nothing, not even a zombie waiting to be reaped, holds `pid`:
    /// `kill(pid, 0)` fails with ESRCH only then.
    #[cfg(unix)]
    fn process_is_gone(pid: u32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        let pid = i32::try_from(pid).unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        let result = unsafe { kill(pid, 0) };
        result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(3)
    }

    #[cfg(unix)]
    #[test]
    fn close_reaps_a_terminal_that_ignores_hangup() {
        let folder = tempfile::tempdir().unwrap();
        let (events, receiver) = std::sync::mpsc::channel();
        let notifier = Notifier {
            launch: Arc::new(()),
            surface: deck_protocol::SurfaceId(1),
            events,
        };
        let info = SurfaceInfo {
            id: notifier.surface,
            kind: deck_protocol::SurfaceKind::Terminal {
                program: Some("sh".to_owned()),
                arguments: Vec::new(),
            },
            title: String::new(),
            icon: SurfaceIcon::Terminal,
            directory: folder.path().to_string_lossy().into_owned(),
            project: None,
            running: true,
        };
        let program = TerminalSurface::spawn(
            info,
            Some("sh"),
            &[
                "-c".to_owned(),
                "trap '' HUP; echo ready; exec sleep 10".to_owned(),
            ],
            None,
            notifier,
            None,
        )
        .unwrap();
        let pid = test_only::CHILD_PID.take().unwrap();
        let ready = receiver.recv_timeout(std::time::Duration::from_secs(2));
        program.close();
        program.wait_for_exit().unwrap();
        assert!(matches!(ready, Ok(SurfaceEvent::Changed(_))));
        assert!(process_is_gone(pid));
    }

    /// Wherever a spawn fails after its program started, the program is
    /// ended and reaped, never left running or a zombie.
    #[cfg(unix)]
    #[test]
    fn a_spawn_that_fails_partway_leaves_no_child_behind() {
        for step in ["reader", "waiter thread", "reader thread"] {
            let folder = tempfile::tempdir().unwrap();
            let (events, _receiver) = std::sync::mpsc::channel();
            let notifier = Notifier {
                launch: Arc::new(()),
                surface: deck_protocol::SurfaceId(1),
                events,
            };
            let info = SurfaceInfo {
                id: deck_protocol::SurfaceId(1),
                kind: deck_protocol::SurfaceKind::Terminal {
                    program: Some("sleep".to_owned()),
                    arguments: Vec::new(),
                },
                title: String::new(),
                icon: SurfaceIcon::Terminal,
                directory: folder.path().to_string_lossy().into_owned(),
                project: None,
                running: true,
            };
            test_only::FAILING_STEP.set(Some(step));
            let result = TerminalSurface::spawn(
                info,
                Some("sleep"),
                &["600".to_owned()],
                None,
                notifier,
                None,
            );
            test_only::FAILING_STEP.set(None);
            assert!(result.is_err(), "the spawn failing at {step} succeeded");
            let pid = test_only::CHILD_PID
                .take()
                .expect("the program started before the failure");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !process_is_gone(pid) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the program (pid {pid}) is still there after the spawn failed at {step}"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn find_program_finds_a_program_by_name_or_by_path() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("tool"), "").unwrap();
        let path = std::env::join_paths(["/nonexistent", folder.path().to_str().unwrap()]).unwrap();
        let empty = std::ffi::OsStr::new("");
        assert_eq!(find_program("tool", &path, "/"), Ok(()));
        assert_eq!(
            find_program("missing", &path, "/"),
            Err("it was not found on the PATH")
        );
        assert!(find_program("tool", empty, "/").is_err());
        let full = folder.path().join("tool");
        assert_eq!(find_program(full.to_str().unwrap(), empty, "/"), Ok(()));
        assert_eq!(
            find_program("/nonexistent/tool", &path, "/"),
            Err("there is no such file")
        );
    }

    /// portable-pty takes a relative path from the surface's folder, not the
    /// host's: `./tool` there, and a relative PATH folder under it. A name
    /// with a slash that does not start with `.` is still looked for in each
    /// PATH folder.
    #[cfg(unix)]
    #[test]
    fn find_program_takes_relative_paths_from_the_surface_s_folder() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder.path().join("bin/sub")).unwrap();
        std::fs::write(folder.path().join("tool"), "").unwrap();
        std::fs::write(folder.path().join("bin/sub/nested"), "").unwrap();
        let directory = folder.path().to_str().unwrap();
        let empty = std::ffi::OsStr::new("");
        assert_eq!(find_program("./tool", empty, directory), Ok(()));
        let bin = format!("{directory}/bin");
        assert_eq!(find_program("../tool", empty, &bin), Ok(()));
        assert_eq!(
            find_program("./missing", empty, directory),
            Err("there is no such file in the tab's folder")
        );
        let bin_sub = std::ffi::OsStr::new("bin/sub");
        assert_eq!(find_program("nested", bin_sub, directory), Ok(()));
        let bin = std::ffi::OsStr::new("bin");
        assert_eq!(find_program("sub/nested", bin, directory), Ok(()));
        let elsewhere = std::ffi::OsStr::new("/nonexistent");
        assert!(find_program("bin/sub/nested", elsewhere, directory).is_err());
    }

    #[test]
    fn a_narrow_panel_still_fits_a_wide_character() {
        let (_, columns) = clamp_size(1, 1);
        let term = fed_term(usize::from(columns), "\u{6f22}");
        let grid = live_grid(&term);
        assert_eq!(grid.cells[0].text, '\u{6f22}');
        assert!(grid.cells[1].style.contains(Style::WIDE_SPACER));
    }

    #[test]
    fn bracketed_paste_has_just_one_end_marker_even_with_nested_markers() {
        let text = "one\r\ntwo\nthree";
        assert_eq!(paste_text(text, false), "one\rtwo\rthree");
        assert_eq!(paste_text(text, true), "\x1b[200~one\rtwo\rthree\x1b[201~");
        for input in ["\x1b[201~text", "\x1b\x1b[201~[201~text"] {
            let paste = paste_text(input, true);
            assert!(paste.ends_with("text\x1b[201~"));
            assert_eq!(paste.matches("\x1b[201~").count(), 1);
        }
    }

    #[test]
    fn hyperlink_targets_travel_with_live_and_scrolled_frames() {
        let term = fed_term(
            20,
            "\x1b]8;;https://example.com\x1b\\site\x1b]8;;\x1b\\ plain",
        );
        for grid in [live_grid(&term), history_grid(&term, 0)] {
            assert_eq!(
                grid.links,
                vec![deck_protocol::Hyperlink {
                    cells: 0..4,
                    uri: "https://example.com".into()
                }]
            );
            let mut old = grid.clone();
            old.links.clear();
            let update = deck_protocol::frames::diff(&old, &grid).unwrap();
            deck_protocol::frames::apply(&mut old, &update).unwrap();
            assert_eq!(old, grid);
        }
    }

    #[test]
    fn selection_can_distinguish_wraps_and_cannot_read_concealed_text() {
        let term = fed_term(5, "abcdef\r\n12345\r\n\x1b[8mhide");
        assert!(!output_text(&term).contains("hide"));
        for grid in [live_grid(&term), history_grid(&term, 0)] {
            assert!(grid.cells[4].style.contains(Style::WRAPPED));
            assert!(!grid.cells[14].style.contains(Style::WRAPPED));
            assert_eq!(grid.cells[15].text, ' ');
        }
        let term = fed_term(5, "abcd漢");
        let grid = live_grid(&term);
        assert!(grid.cells[4].style.contains(Style::WRAP_PADDING));
        assert!(grid.cells[4].style.contains(Style::WRAPPED));
        assert_eq!(output_text(&term), "abcd漢");
    }

    #[test]
    fn output_text_saves_a_wrapped_line_as_one_line() {
        // 10 columns: the first line wraps once; the second fits exactly
        // and must not swallow the third.
        let term = fed_term(10, "abcdefghijklmno\r\n0123456789\r\nnext");
        assert_eq!(output_text(&term), "abcdefghijklmno\n0123456789\nnext");
    }

    #[test]
    fn replay_text_dims_every_restart_marker_and_adds_one() {
        let saved = format!("one\n{RESTORED_MARKER}\ntwo");
        let dimmed = format!("\x1b[2m{RESTORED_MARKER}\x1b[0m");
        assert_eq!(
            replay_text(&saved),
            format!("one\r\n{dimmed}\r\ntwo\r\n{dimmed}\r\n")
        );
        // Fed to a terminal and saved again, the text is what it was.
        let term = fed_term(40, &replay_text("one"));
        assert_eq!(output_text(&term), format!("one\n{RESTORED_MARKER}"));
    }

    #[test]
    fn replay_text_leaves_out_a_restart_that_repeats_the_one_before() {
        let dimmed = format!("\x1b[2m{RESTORED_MARKER}\x1b[0m");
        let saved = format!(
            "work\n{RESTORED_MARKER}\nbanner\n$\n{RESTORED_MARKER}\nbanner\n$\n{RESTORED_MARKER}\nbanner\n$ ls\n{RESTORED_MARKER}\nbanner\n$"
        );
        assert_eq!(
            replay_text(&saved),
            format!(
                "work\r\n{dimmed}\r\nbanner\r\n$\r\n{dimmed}\r\nbanner\r\n$ ls\r\n{dimmed}\r\nbanner\r\n$\r\n{dimmed}\r\n"
            )
        );
    }

    #[test]
    fn replayed_output_stays_in_the_scrollback_when_the_screen_grows() {
        let mut term = fed_term(20, &replay_text("one\ntwo"));
        leave_screen_to_conpty(&mut term);
        let rows = term.screen_lines() + 5;
        let pulled = lines_pulled_from_history(&term, rows);
        assert!(pulled > 0);
        term.resize(TermSize::new(20, rows));
        return_lines_to_history(&mut term, pulled);
        let screen_is_empty = (0..term.screen_lines()).all(|line| {
            let row = &term.grid()[Line(i32::try_from(line).unwrap())];
            (0..term.columns()).all(|column| row[Column(column)].c == ' ')
        });
        assert!(screen_is_empty);
        assert_eq!(
            term.grid().cursor.point,
            alacritty_terminal::index::Point::new(Line(0), Column(0))
        );
        assert_eq!(output_text(&term), format!("one\ntwo\n{RESTORED_MARKER}"));
    }

    #[test]
    fn convert_cell_swaps_colors_for_inverse_text() {
        let colors = alacritty_terminal::term::color::Colors::default();
        let cell = alacritty_terminal::term::cell::Cell {
            c: 'x',
            fg: Color::Named(NamedColor::Red),
            bg: Color::Named(NamedColor::Background),
            flags: Flags::INVERSE | Flags::BOLD,
            extra: None,
        };
        let converted = convert_cell(&cell, &colors);
        assert_eq!(converted.background, palette::indexed(1));
        assert_eq!(converted.foreground, palette::BACKGROUND);
        assert!(converted.style.contains(Style::BOLD));
    }
}
