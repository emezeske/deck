//! A Neovim surface: `nvim --embed` on the host, attached as a UI over its
//! msgpack-RPC protocol with `ext_linegrid`, so Neovim sends its screen as
//! grid updates and Deck turns them into the same grid a terminal produces.
//! Unsaved edits live in that process, on the host, so they follow the owner
//! between clients.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use deck_protocol::{Cell, Cursor, CursorShape, Grid, Key, Rgb, Style, SurfaceInfo, unit};
use rmpv::Value;

use crate::keys;
use crate::surface::{Notifier, Surface, SurfaceEvent, clamp_size};

const INITIAL_ROWS: u16 = 24;
const INITIAL_COLUMNS: u16 = 80;
/// How long an editor may take to save its history and exit.
const EXIT_TIME: Duration = Duration::from_millis(500);

#[derive(Clone, serde::Deserialize)]
pub(crate) struct Buffer {
    #[serde(default)]
    pub(crate) active: bool,
    pub(crate) path: String,
    #[serde(default, deserialize_with = "present")]
    pub(crate) lines: Option<Arc<Vec<String>>>,
    #[serde(default, deserialize_with = "present", rename = "cursor")]
    _cursor: Option<(std::num::NonZeroU32, u32)>,
}

// Lua omits absent fields and treats JSON null as a distinct value.
fn present<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

#[derive(serde::Deserialize)]
struct Checkpoint {
    version: u32,
    buffers: Vec<Buffer>,
}

pub(crate) struct NeovimSurface {
    info: SurfaceInfo,
    screen: Arc<Mutex<Screen>>,
    /// `None` once the editor was told to exit.
    stdin: Mutex<Option<BufWriter<ChildStdin>>>,
    next_request: AtomicU64,
    child: Mutex<Option<EditorProcess>>,
}

impl Drop for NeovimSurface {
    fn drop(&mut self) {
        // Dropping the fields would close the pipe and kill at once.
        self.close();
    }
}

struct EditorProcess(Child);

impl EditorProcess {
    /// Whether it ended by itself in time.
    fn exits_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            match self.0.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(None) => return false,
                Err(error) => {
                    tracing::warn!(%error, "could not wait for Neovim");
                    return false;
                }
            }
        }
    }
}

impl Drop for EditorProcess {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            tracing::warn!(%error, "could not end Neovim");
        }
        crate::surface::reap(&mut self.0);
    }
}

impl NeovimSurface {
    pub(crate) fn spawn(
        info: SurfaceInfo,
        recovery: Option<&str>,
        notifier: Notifier,
    ) -> anyhow::Result<Arc<Self>> {
        // DECK_NVIM names a Neovim that is not on PATH.
        let program = std::env::var("DECK_NVIM").unwrap_or_else(|_| "nvim".to_owned());
        // Its language servers can outgrow everything else in the host.
        let mut command = unit::command(
            &program,
            crate::platform::surface_path().map(OsStr::new),
            Some(Path::new(&info.directory)),
            &format!("deck-editor-{}-{}", info.id.0, uuid::Uuid::new_v4()),
            unit::Kind::Program,
        );
        command
            .arg("--embed")
            // Start the event loop without waiting for UI attachment. If
            // the host dies during startup, Neovim can otherwise wait for
            // an attach forever even after its input pipe reaches EOF.
            .arg("--headless")
            // Each Deck editor has its own recovery file. Sharing a swap
            // file would block startup at E325 after an abrupt host exit.
            .arg("-n")
            .current_dir(&info.directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(test)]
        test_only_isolate(&mut command, &info);
        // Also where `nvim` is looked up: std searches a PATH set here.
        if let Some(path) = crate::platform::surface_path() {
            command.env("PATH", path);
        }
        // Neovim is a console program. Started by a host that has no
        // console, Windows would give it a console window of its own.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child =
            EditorProcess(command.spawn().with_context(|| {
                format!("starting {program} (set DECK_NVIM if it is not on PATH)")
            })?);
        let stdin = child
            .0
            .stdin
            .take()
            .context("Neovim's stdin was not piped")?;
        let stdout = child
            .0
            .stdout
            .take()
            .context("Neovim's stdout was not piped")?;
        let screen = Arc::new(Mutex::new(Screen::new(INITIAL_ROWS, INITIAL_COLUMNS)));
        let surface = Arc::new(Self {
            info,
            screen: Arc::clone(&screen),
            stdin: Mutex::new(Some(BufWriter::new(stdin))),
            next_request: AtomicU64::new(1),
            child: Mutex::new(Some(child)),
        });
        let options = vec![
            (Value::from("ext_linegrid"), Value::from(true)),
            (Value::from("rgb"), Value::from(true)),
        ];
        surface.request(
            "nvim_ui_attach",
            vec![
                Value::from(INITIAL_COLUMNS),
                Value::from(INITIAL_ROWS),
                Value::Map(options),
            ],
        )?;
        // Neovim reports its title to an attached UI (`set_title`) only with
        // 'title' on; 'titlestring' %t makes it the current buffer's file
        // name ("main.rs", or "[No Name]"), which names the tab. Set after
        // the owner's config has run, so it wins over theirs: Deck shows the
        // title in a tab, not a window bar.
        for (option, value) in [
            ("title", Value::from(true)),
            ("titlestring", Value::from("%t")),
        ] {
            surface.request(
                "nvim_set_option_value",
                vec![Value::from(option), value, Value::Map(Vec::new())],
            )?;
        }
        // Its Syntax autocommand must exist before a restore opens files.
        surface.request(
            "nvim_exec_lua",
            vec![
                Value::from(include_str!("highlights.lua")),
                Value::Array(Vec::new()),
            ],
        )?;
        let surface_id = notifier.surface;
        // Only a restore has work at risk. Until spawn returns, no other
        // caller can take the next request number.
        let recovery_request = surface.next_request.load(Ordering::Relaxed);
        let (started, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name(format!("neovim-{}", surface_id.0))
            .spawn(move || {
                read_messages(
                    BufReader::new(stdout),
                    &screen,
                    &notifier,
                    recovery_request,
                    &started,
                );
            })
            .context("starting Neovim's reader thread")?;
        // Start draining redraws before writing a potentially large snapshot
        // to the other pipe. Pass data as an argument, never Lua source.
        surface.request(
            "nvim_exec_lua",
            vec![
                Value::from(include_str!("recovery.lua")),
                Value::Array(recovery.into_iter().map(Value::from).collect()),
            ],
        )?;
        if recovery.is_some() {
            ready
                .recv_timeout(std::time::Duration::from_secs(5))
                .context("waiting for Neovim to restore the checkpoint")??;
        }
        Ok(surface)
    }

    fn lua_receipt(
        &self,
        script: &'static str,
        arguments: Vec<Value>,
    ) -> anyhow::Result<Option<String>> {
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = std::sync::mpsc::channel();
        {
            let mut screen = self.screen.lock().unwrap_or_else(PoisonError::into_inner);
            anyhow::ensure!(screen.receipt.is_none(), "editor is busy");
            screen.receipt = Some((id, sender));
        }
        // No screen lock across I/O. A late reply must never satisfy the
        // next request or cause a second attempt at the same insertion.
        let result = self
            .write_request(
                id,
                "nvim_exec_lua",
                vec![script.into(), Value::Array(arguments)],
            )
            .and_then(|()| {
                receiver
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .context("waiting for Neovim receipt")?
            });
        self.screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .receipt = None;
        result
    }

    /// Fire and forget. Dictation, Git and checkpoint restoration track replies.
    fn request(&self, method: &str, parameters: Vec<Value>) -> anyhow::Result<()> {
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        self.write_request(id, method, parameters)
    }

    fn write_request(&self, id: u64, method: &str, parameters: Vec<Value>) -> anyhow::Result<()> {
        let message = Value::Array(vec![
            Value::from(0),
            Value::from(id),
            Value::from(method),
            Value::Array(parameters),
        ]);
        let mut stdin = self.stdin.lock().unwrap_or_else(PoisonError::into_inner);
        let stdin = stdin.as_mut().context("the editor was closed")?;
        rmpv::encode::write_value(stdin, &message)
            .with_context(|| format!("sending {method} to Neovim"))?;
        stdin
            .flush()
            .with_context(|| format!("sending {method} to Neovim"))
    }
}

impl Surface for NeovimSurface {
    fn info(&self) -> SurfaceInfo {
        let mut info = self.info.clone();
        if let Some(title) = &self
            .screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .title
        {
            info.title.clone_from(title);
        }
        info
    }

    fn snapshot(&self) -> Grid {
        self.screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .grid()
    }

    fn buffers(&self) -> Vec<Buffer> {
        self.screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .buffers
            .clone()
    }

    fn edit(&self, path: &str, line: u32, column: u32) -> anyhow::Result<()> {
        // A file name is data, never Ex or Lua source.
        self.request(
            "nvim_exec_lua",
            vec![
                include_str!("edit.lua").into(),
                Value::Array(vec![path.into(), line.max(1).into(), column.max(1).into()]),
            ],
        )
    }

    fn editor_click(&self, row: u16, column: u16) -> anyhow::Result<()> {
        for action in ["press", "release"] {
            self.request(
                "nvim_input_mouse",
                vec![
                    "left".into(),
                    action.into(),
                    "".into(),
                    0.into(),
                    row.into(),
                    column.into(),
                ],
            )?;
        }
        Ok(())
    }

    fn scroll_editor(&self, top: u32) -> anyhow::Result<()> {
        self.request(
            "nvim_exec_lua",
            vec![
                include_str!("scroll_editor.lua").into(),
                Value::Array(vec![top.into()]),
            ],
        )
    }

    fn key(&self, key: &Key) -> anyhow::Result<()> {
        let Some(input) = keys::neovim_input(key) else {
            return Ok(());
        };
        self.request("nvim_input", vec![Value::from(input)])
    }

    fn wheel(&self, lines: i32, row: u16, column: u16) -> anyhow::Result<bool> {
        let direction = if lines > 0 { "up" } else { "down" };
        // Neovim's default wheel step is three lines, like the host OS.
        for _ in 0..lines.unsigned_abs().div_ceil(3) {
            self.request(
                "nvim_input_mouse",
                vec![
                    "wheel".into(),
                    direction.into(),
                    "".into(),
                    0.into(),
                    row.into(),
                    column.into(),
                ],
            )?;
        }
        Ok(true)
    }

    fn dictate(&self, edit: Option<(String, String)>) -> anyhow::Result<Option<String>> {
        let arguments = if let Some((ticket, text)) = edit {
            anyhow::ensure!(
                ticket.len() == 36
                    && text.len() <= 128 * 1024
                    && !text.trim().is_empty()
                    && !text.chars().any(|c| c.is_control() && c != '\n'),
                "invalid dictation"
            );
            vec![ticket.into(), text.into()]
        } else {
            vec![uuid::Uuid::new_v4().to_string().into()]
        };
        self.lua_receipt(include_str!("dictate.lua"), arguments)
            .context("Neovim dictation")
    }

    fn git_diff(&self, path: &str, left: String, right: Option<String>) -> anyhow::Result<()> {
        let mut args = vec![path.into(), left.into()];
        if let Some(snapshot) = right {
            args.push(snapshot.into());
        }
        self.lua_receipt(include_str!("git_diff.lua"), args)
            .context("opening Neovim diff")?;
        Ok(())
    }

    fn paste(&self, text: &str) -> anyhow::Result<()> {
        // Phase -1: the whole paste in one call.
        self.request(
            "nvim_paste",
            vec![Value::from(text), Value::from(true), Value::from(-1)],
        )
    }

    fn resize(&self, rows: u16, columns: u16) -> anyhow::Result<()> {
        let (rows, columns) = clamp_size(rows, columns);
        self.request(
            "nvim_ui_try_resize",
            vec![Value::from(columns), Value::from(rows)],
        )
    }

    fn close(&self) {
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut child) = child else {
            return;
        };
        // Neovim saves its history (shada) when it exits, and does so when
        // this pipe closes. Killed while saving, it leaves a temporary file.
        // After 26 of those it can never save again, so give it time. It
        // normally needs under 50 ms, but the owner's exit commands may hang.
        let told = match self.stdin.try_lock() {
            Ok(mut stdin) => stdin.take().is_some(),
            Err(TryLockError::Poisoned(stdin)) => stdin.into_inner().take().is_some(),
            // A writer is stuck on an editor that stopped reading.
            Err(TryLockError::WouldBlock) => false,
        };
        if !told || !child.exits_within(EXIT_TIME) {
            tracing::warn!("Neovim did not exit by itself, ending it");
        }
        drop(child);
    }
}

/// Keeps a test's editor out of the developer's own Neovim history.
#[cfg(test)]
fn test_only_isolate(command: &mut std::process::Command, info: &SurfaceInfo) {
    command.env(
        "XDG_STATE_HOME",
        std::path::Path::new(&info.directory).join("state"),
    );
}

fn replace_buffers(screen: &Mutex<Screen>, buffers: Vec<Buffer>, notifier: &Notifier) {
    // Cursor movement also checkpoints. Compare only unsaved text and keep
    // potentially large comparisons outside the screen lock.
    let mut current: HashMap<_, _> = buffers
        .iter()
        .filter_map(|b| Some((b.path.clone(), Arc::clone(b.lines.as_ref()?))))
        .collect();
    let previous = {
        let mut state = screen.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut state.buffers, buffers)
    };
    let mut paths = Vec::new();
    for buffer in previous {
        if let Some(lines) = buffer.lines
            && current.remove(&buffer.path).as_ref() != Some(&lines)
        {
            paths.push(buffer.path);
        }
    }
    paths.extend(current.into_keys());
    if !paths.is_empty()
        && notifier
            .events
            .send(SurfaceEvent::BuffersChanged(paths))
            .is_err()
    {
        tracing::debug!("buffer change after the host stopped");
    }
}

/// Reads Neovim's messages until it exits, applying redraw events to the
/// screen and telling the host at each `flush`, when the screen is whole.
fn read_messages(
    mut stdout: impl std::io::Read,
    screen: &Mutex<Screen>,
    notifier: &Notifier,
    recovery_request: u64,
    started: &std::sync::mpsc::Sender<anyhow::Result<()>>,
) {
    loop {
        let message = match rmpv::decode::read_value(&mut stdout) {
            Ok(message) => message,
            Err(error) => {
                tracing::info!(surface = notifier.surface.0, %error, "Neovim's output ended");
                break;
            }
        };
        let Some(parts) = message.as_array() else {
            continue;
        };
        match parts.first().and_then(Value::as_u64) {
            // A notification: [2, method, parameters].
            Some(2) if parts.get(1).and_then(Value::as_str) == Some("deck_checkpoint") => {
                if let Some(text) = parts
                    .get(2)
                    .and_then(Value::as_array)
                    .and_then(|args| args.first())
                    .and_then(Value::as_str)
                {
                    // Keep the last recovery file if this notification cannot
                    // be read or its format is unknown to recovery.lua.
                    let checkpoint = match serde_json::from_str::<Checkpoint>(text) {
                        Ok(checkpoint) => checkpoint,
                        Err(error) => {
                            tracing::warn!(%error, "reading editor buffers");
                            continue;
                        }
                    };
                    if checkpoint.version != 1 {
                        tracing::warn!(
                            version = checkpoint.version,
                            "unknown editor checkpoint format"
                        );
                        continue;
                    }
                    replace_buffers(screen, checkpoint.buffers, notifier);
                    if notifier
                        .events
                        .send(SurfaceEvent::EditorCheckpoint(
                            notifier.surface,
                            text.to_owned(),
                        ))
                        .is_err()
                    {
                        tracing::debug!("editor checkpoint after the host stopped");
                    }
                }
            }
            Some(2) if parts.get(1).and_then(Value::as_str) == Some("deck_viewport") => {
                if let Some([a, b, c, path]) =
                    parts.get(2).and_then(Value::as_array).map(Vec::as_slice)
                    && let (Some(top), Some(bottom), Some(total)) =
                        (a.as_u64(), b.as_u64(), c.as_u64())
                    && let (Ok(top), Ok(bottom), Ok(total)) = (
                        u32::try_from(top),
                        u32::try_from(bottom),
                        u32::try_from(total),
                    )
                    && top > 0
                    && top <= bottom
                    && bottom <= total
                {
                    let mut state = screen.lock().unwrap_or_else(PoisonError::into_inner);
                    state.viewport = Some(deck_protocol::Viewport { top, bottom, total });
                    state.editor_path = path.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                    drop(state);
                    if deck_protocol::profiling() {
                        tracing::info!(top, "received viewport");
                    }
                    notifier.changed();
                }
            }
            Some(2) if parts.get(1).and_then(Value::as_str) == Some("redraw") => {
                let Some(batches) = parts.get(2).and_then(Value::as_array) else {
                    continue;
                };
                let mut screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
                // Every batch is applied, including those after a flush, so
                // this must not short-circuit.
                let mut flushed = false;
                for batch in batches {
                    flushed |= screen.apply(batch);
                }
                drop(screen);
                if flushed {
                    notifier.changed();
                }
            }
            // A reply: [1, id, error, result].
            Some(1) => {
                let error = parts.get(2).filter(|error| !error.is_nil());
                if let Some((id, sender)) = &screen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .receipt
                    && parts.get(1).and_then(Value::as_u64) == Some(*id)
                {
                    let result = match (error, parts.get(3)) {
                        (None, Some(Value::Nil)) => Ok(None),
                        (None, Some(value)) => value
                            .as_str()
                            .map(|s| Some(s.to_owned()))
                            .context("invalid editor receipt"),
                        _ => Err(anyhow::anyhow!(
                            "Neovim refused the editor request: {error:?}"
                        )),
                    };
                    if sender.send(result).is_err() {
                        tracing::warn!("late editor receipt");
                    }
                    continue;
                }
                if let Some(error) = error {
                    tracing::warn!(%error, "Neovim refused a request");
                }
                if parts.get(1).and_then(Value::as_u64) == Some(recovery_request) {
                    let result = match error {
                        Some(error) => Err(anyhow::anyhow!("Neovim recovery failed: {error}")),
                        None => Ok(()),
                    };
                    let _sent = started.send(result).is_ok();
                }
            }
            _ => {}
        }
    }
    // Quitting without saving produces no final checkpoint. Viewers need
    // to read from disk again even if the editor tab stays open.
    replace_buffers(screen, Vec::new(), notifier);
    notifier.exited();
}

/// A highlight Neovim defined with `hl_attr_define`.
#[derive(Clone, Copy, Default)]
struct Highlight {
    foreground: Option<Rgb>,
    background: Option<Rgb>,
    reverse: bool,
    style: Style,
}

#[derive(Clone, Copy)]
struct ScreenCell {
    text: char,
    highlight: u64,
    wide_spacer: bool,
}

const BLANK: ScreenCell = ScreenCell {
    text: ' ',
    highlight: 0,
    wide_spacer: false,
};

/// Neovim's screen as its redraw events describe it. Cells keep highlight
/// ids, resolved to colors only when a grid is taken, because Neovim can
/// redefine a highlight or the default colors without resending the cells.
struct Screen {
    receipt: Option<(u64, EditorReply)>,
    buffers: Vec<Buffer>,
    rows: u16,
    columns: u16,
    cells: Vec<ScreenCell>,
    highlights: HashMap<u64, Highlight>,
    default_foreground: Rgb,
    default_background: Rgb,
    viewport: Option<deck_protocol::Viewport>,
    editor_path: Option<String>,
    cursor_row: u16,
    cursor_column: u16,
    mode_shapes: Vec<CursorShape>,
    cursor_shape: CursorShape,
    /// What Neovim last set as its title (`set_title`): the current buffer's
    /// file name, by the `titlestring` set at start. `None` until it does.
    title: Option<String>,
}

type EditorReply = std::sync::mpsc::Sender<anyhow::Result<Option<String>>>;

impl Screen {
    fn new(rows: u16, columns: u16) -> Self {
        Self {
            receipt: None,
            rows,
            columns,
            cells: vec![BLANK; usize::from(rows) * usize::from(columns)],
            highlights: HashMap::new(),
            default_foreground: Rgb::new(0xe0, 0xe2, 0xea),
            default_background: Rgb::new(0x14, 0x16, 0x1b),
            viewport: None,
            editor_path: None,
            buffers: Vec::new(),
            cursor_row: 0,
            cursor_column: 0,
            mode_shapes: Vec::new(),
            cursor_shape: CursorShape::Block,
            title: None,
        }
    }

    fn grid(&self) -> Grid {
        let resolve = |cell: &ScreenCell| {
            let highlight = self
                .highlights
                .get(&cell.highlight)
                .copied()
                .unwrap_or_default();
            let mut foreground = highlight.foreground.unwrap_or(self.default_foreground);
            let mut background = highlight.background.unwrap_or(self.default_background);
            if highlight.reverse {
                std::mem::swap(&mut foreground, &mut background);
            }
            let style = if cell.wide_spacer {
                highlight.style.with(Style::WIDE_SPACER)
            } else {
                highlight.style
            };
            Cell {
                text: cell.text,
                foreground,
                background,
                style,
            }
        };
        Grid {
            links: Vec::new(),
            rows: self.rows,
            columns: self.columns,
            cells: self.cells.iter().map(resolve).collect(),
            viewport: self.viewport,
            editor_path: self.editor_path.clone(),
            cursor: Some(Cursor {
                row: self.cursor_row,
                column: self.cursor_column,
                shape: self.cursor_shape,
            }),
            default_foreground: self.default_foreground,
            default_background: self.default_background,
        }
    }

    /// Applies one batch of a redraw notification: `[name, arguments...]`,
    /// each arguments array one call. Returns whether the batch was a
    /// `flush`. Malformed events are skipped, never trusted.
    fn apply(&mut self, batch: &Value) -> bool {
        let Some(parts) = batch.as_array() else {
            return false;
        };
        let Some(name) = parts.first().and_then(Value::as_str) else {
            return false;
        };
        if name == "flush" {
            return true;
        }
        for arguments in parts.iter().skip(1).filter_map(Value::as_array) {
            if let Err(error) = self.apply_call(name, arguments) {
                tracing::debug!(%error, event = name, "skipped a malformed redraw event");
            }
        }
        false
    }

    fn apply_call(&mut self, name: &str, arguments: &[Value]) -> anyhow::Result<()> {
        let integer = |index: usize| -> anyhow::Result<i64> {
            arguments
                .get(index)
                .and_then(Value::as_i64)
                .with_context(|| format!("argument {index} is not an integer"))
        };
        let small = |index: usize| -> anyhow::Result<u16> { Ok(u16::try_from(integer(index)?)?) };
        match name {
            // [grid, width, height]
            "grid_resize" => {
                let (rows, columns) = clamp_size(small(2)?, small(1)?);
                self.rows = rows;
                self.columns = columns;
                self.cells = vec![BLANK; usize::from(rows) * usize::from(columns)];
            }
            "grid_clear" => self.cells.fill(BLANK),
            "grid_cursor_goto" => {
                self.cursor_row = small(1)?;
                self.cursor_column = small(2)?;
            }
            "grid_line" => self.grid_line(small(1)?, small(2)?, arguments.get(3))?,
            "grid_scroll" => {
                self.grid_scroll(small(1)?, small(2)?, small(3)?, small(4)?, integer(5)?);
            }
            "default_colors_set" => {
                if let Ok(foreground) = u32::try_from(integer(0)?) {
                    self.default_foreground = Rgb::from_packed(foreground);
                }
                if let Ok(background) = u32::try_from(integer(1)?) {
                    self.default_background = Rgb::from_packed(background);
                }
            }
            "hl_attr_define" => {
                let id = u64::try_from(integer(0)?)?;
                let attributes = arguments
                    .get(1)
                    .and_then(Value::as_map)
                    .context("hl_attr_define without attributes")?;
                self.highlights.insert(id, parse_highlight(attributes));
            }
            "mode_info_set" => {
                let modes = arguments
                    .get(1)
                    .and_then(Value::as_array)
                    .context("mode_info_set without modes")?;
                self.mode_shapes = modes.iter().map(mode_cursor_shape).collect();
            }
            "mode_change" => {
                let index = usize::try_from(integer(1)?)?;
                if let Some(shape) = self.mode_shapes.get(index) {
                    self.cursor_shape = *shape;
                }
            }
            // [title]
            "set_title" => {
                let title = arguments
                    .first()
                    .and_then(Value::as_str)
                    .context("set_title without a title")?
                    .trim();
                self.title = (!title.is_empty()).then(|| title.to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    /// `grid_line`: cells from a starting column, each `[text, highlight?,
    /// repeat?]`. A cell without a highlight keeps the previous cell's.
    fn grid_line(&mut self, row: u16, start: u16, cells: Option<&Value>) -> anyhow::Result<()> {
        if row >= self.rows {
            bail!("row {row} is past the screen's {} rows", self.rows);
        }
        let cells = cells
            .and_then(Value::as_array)
            .context("grid_line without cells")?;
        let row_start = usize::from(row) * usize::from(self.columns);
        let mut column = usize::from(start);
        let mut highlight = 0;
        for cell in cells {
            let Some(parts) = cell.as_array() else {
                continue;
            };
            let text = parts.first().and_then(Value::as_str).unwrap_or(" ");
            if let Some(id) = parts.get(1).and_then(Value::as_u64) {
                highlight = id;
            }
            let repeat = parts.get(2).and_then(Value::as_u64).unwrap_or(1);
            // The right half of a wide character arrives as an empty cell.
            let screen_cell = ScreenCell {
                text: text.chars().next().unwrap_or(' '),
                highlight,
                wide_spacer: text.is_empty(),
            };
            for _ in 0..repeat {
                if column >= usize::from(self.columns) {
                    break;
                }
                if let Some(target) = self.cells.get_mut(row_start + column) {
                    *target = screen_cell;
                }
                column += 1;
            }
        }
        Ok(())
    }

    /// `grid_scroll`: moves the rows of a region up (positive) or down
    /// (negative). The rows it uncovers keep their old cells; Neovim
    /// redraws them with `grid_line`.
    fn grid_scroll(&mut self, top: u16, bottom: u16, left: u16, right: u16, rows: i64) {
        let (top, bottom) = (usize::from(top), usize::from(bottom.min(self.rows)));
        let (left, right) = (usize::from(left), usize::from(right.min(self.columns)));
        let Ok(distance) = usize::try_from(rows.unsigned_abs()) else {
            return;
        };
        if top >= bottom || left >= right || distance >= bottom - top {
            return;
        }
        let columns = usize::from(self.columns);
        let copy_row = |cells: &mut Vec<ScreenCell>, from: usize, to: usize| {
            cells.copy_within(
                from * columns + left..from * columns + right,
                to * columns + left,
            );
        };
        if rows > 0 {
            for row in top..bottom - distance {
                copy_row(&mut self.cells, row + distance, row);
            }
        } else {
            for row in (top + distance..bottom).rev() {
                copy_row(&mut self.cells, row - distance, row);
            }
        }
    }
}

fn parse_highlight(attributes: &[(Value, Value)]) -> Highlight {
    let mut highlight = Highlight::default();
    for (key, value) in attributes {
        let flag = value.as_bool().unwrap_or(false);
        let color = value
            .as_u64()
            .and_then(|packed| u32::try_from(packed).ok())
            .map(Rgb::from_packed);
        match key.as_str() {
            Some("foreground") => highlight.foreground = color,
            Some("background") => highlight.background = color,
            Some("reverse") => highlight.reverse = flag,
            Some("bold") if flag => highlight.style = highlight.style.with(Style::BOLD),
            Some("italic") if flag => highlight.style = highlight.style.with(Style::ITALIC),
            Some("underline" | "undercurl" | "underdouble" | "underdotted" | "underdashed")
                if flag =>
            {
                highlight.style = highlight.style.with(Style::UNDERLINE);
            }
            Some("strikethrough") if flag => {
                highlight.style = highlight.style.with(Style::STRIKETHROUGH);
            }
            _ => {}
        }
    }
    highlight
}

fn mode_cursor_shape(mode: &Value) -> CursorShape {
    let shape = mode.as_map().and_then(|entries| {
        entries
            .iter()
            .find(|(key, _)| key.as_str() == Some("cursor_shape"))
            .and_then(|(_, value)| value.as_str())
    });
    match shape {
        Some("vertical") => CursorShape::Bar,
        Some("horizontal") => CursorShape::Underline,
        _ => CursorShape::Block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_diff_preserves_local_edits_and_keeps_snapshots_read_only() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("[a] b.txt");
        std::fs::write(&path, "old").unwrap();
        let path = path.to_str().unwrap();
        let (events, _receiver) = std::sync::mpsc::channel();
        let editor = spawn_in(directory.path(), events);
        let check = |script| editor.lua_receipt(script, vec![]).unwrap();
        editor.edit(path, 1, 1).unwrap();
        check("assert(vim.api.nvim_get_current_line() == 'old')");
        std::fs::write(path, "updated").unwrap();
        editor.edit(path, 1, 1).unwrap();
        editor.git_diff(path, "base".into(), None).unwrap();
        check(
            r"
            assert(vim.wo.diff and vim.bo.modifiable and vim.bo.buflisted)
            assert(vim.api.nvim_get_current_line() == 'updated')
            vim.api.nvim_set_current_line('unsaved')
        ",
        );
        editor.git_diff(path, "staged".into(), None).unwrap();
        check(
            r"
            assert(vim.bo.modified and vim.api.nvim_get_current_line() == 'unsaved')
            vim.cmd('tabnew')
        ",
        );
        editor
            .git_diff(path, "before".into(), Some("after".into()))
            .unwrap();
        check(
            r"
            assert(vim.api.nvim_get_current_line() == 'after')
            local wins = vim.api.nvim_tabpage_list_wins(0)
            assert(#wins == 2)
            for _, win in ipairs(wins) do
                local options = vim.bo[vim.api.nvim_win_get_buf(win)]
                assert(vim.wo[win].diff and options.readonly and not options.modifiable and not options.buflisted)
            end
            vim.cmd('wincmd h')
            assert(vim.api.nvim_get_current_line() == 'before')
        ",
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "updated");
    }

    fn spawn_in(
        directory: &std::path::Path,
        events: std::sync::mpsc::Sender<SurfaceEvent>,
    ) -> Arc<NeovimSurface> {
        use deck_protocol::{SurfaceIcon, SurfaceId, SurfaceKind};
        NeovimSurface::spawn(
            SurfaceInfo {
                id: SurfaceId(1),
                kind: SurfaceKind::Neovim,
                title: String::new(),
                icon: SurfaceIcon::Neovim,
                directory: directory.display().to_string(),
                project: None,
                running: true,
            },
            None,
            Notifier {
                surface: SurfaceId(1),
                launch: Arc::new(()),
                events,
            },
        )
        .unwrap()
    }

    #[test]
    fn an_ended_editor_saves_its_history_and_leaves_no_temporary_file() {
        for end in [
            |editor: &NeovimSurface| editor.close(),
            |_: &NeovimSurface| {},
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (events, _receiver) = std::sync::mpsc::channel();
            let editor = spawn_in(directory.path(), events);
            editor.lua_receipt("return ''", vec![]).unwrap();
            end(&editor);
            drop(editor);
            let state = directory.path().join("state");
            let data = if cfg!(windows) { "nvim-data" } else { "nvim" };
            let files: Vec<_> = std::fs::read_dir(state.join(data).join("shada"))
                .unwrap()
                .map(|file| file.unwrap().file_name())
                .collect();
            assert_eq!(files, ["main.shada"]);
        }
    }

    #[test]
    fn words_get_the_colors_of_dark_plus() {
        let directory = tempfile::tempdir().unwrap();
        let (events, _receiver) = std::sync::mpsc::channel();
        let editor = spawn_in(directory.path(), events);
        for (name, text) in [
            (
                "a.cpp",
                "enum class Kind { A };\nvoid run(int count) { return this->go(count); }",
            ),
            ("a.py", "class Widget:\n  def run(self): return None"),
            ("a.rs", "struct Widget; fn run() -> u8 { return 1 }"),
        ] {
            let path = directory.path().join(name);
            std::fs::write(&path, text).unwrap();
            editor.edit(path.to_str().unwrap(), 1, 1).unwrap();
            editor
                .lua_receipt(
                    r##"
            local keyword, control, func, type_ = "#569cd6", "#c586c0", "#dcdcaa", "#4ec9b0"
            local expected = ({
                cpp = {enum = keyword, class = keyword, Kind = type_, int = keyword, run = func,
                    count = "", ["return"] = control, this = keyword, go = func},
                python = {class = keyword, Widget = type_, def = keyword, run = func,
                    ["return"] = control, None = keyword},
                rust = {struct = keyword, Widget = type_, fn = keyword, run = func, u8 = type_,
                    ["return"] = control},
            })[vim.bo.filetype]
            for word, color in pairs(expected) do
                local line, column = unpack(vim.fn.searchpos([[\C\<]] .. word .. [[\>]], "nw"))
                local id = vim.fn.synIDtrans(vim.fn.synID(line, column, 1))
                local actual = vim.fn.synIDattr(id, "fg#", "gui"):lower()
                assert(actual == color, vim.bo.filetype .. " " .. word .. ": " .. actual)
            end
        "##,
                    vec![],
                )
                .unwrap();
        }
    }

    fn read_checkpoints(input: &[&str]) -> Vec<SurfaceEvent> {
        let (events, receiver) = std::sync::mpsc::channel();
        let notifier = Notifier {
            surface: deck_protocol::SurfaceId(1),
            launch: Arc::new(()),
            events,
        };
        let mut bytes = Vec::new();
        for &checkpoint in input {
            let message = Value::Array(vec![
                2.into(),
                "deck_checkpoint".into(),
                Value::Array(vec![checkpoint.into()]),
            ]);
            rmpv::encode::write_value(&mut bytes, &message).unwrap();
        }
        let screen = Mutex::new(Screen::new(1, 2));
        read_messages(
            &bytes[..],
            &screen,
            &notifier,
            1,
            &std::sync::mpsc::channel().0,
        );
        assert!(screen.lock().unwrap().buffers.is_empty());
        receiver.try_iter().collect()
    }

    #[test]
    fn unreadable_checkpoints_cannot_replace_recoverable_edits() {
        let good = r#"{"version":1,"buffers":[{"path":"","lines":["work"]}]}"#;
        let saved: Vec<_> = read_checkpoints(&[
            good,
            "{",
            r#"{"version":1,"buffers":{}}"#,
            r#"{"version":2,"buffers":[]}"#,
            r#"{"version":1,"buffers":[{"path":"","lines":null}]}"#,
            r#"{"version":1,"buffers":[{"path":"","cursor":"bad"}]}"#,
            r#"{"version":1,"buffers":[{"path":"","cursor":[0,4]}]}"#,
            good,
        ])
        .into_iter()
        .filter_map(|event| match event {
            SurfaceEvent::EditorCheckpoint(_, text) => Some(text),
            _ => None,
        })
        .collect();
        assert_eq!(saved, [good, good]);
    }

    #[test]
    fn viewers_refresh_for_edits_and_quitting_but_not_cursor_motion() {
        let first = r#"{"version":1,"buffers":[{"path":"doc.md","lines":["first"]}]}"#;
        let second = r#"{"version":1,"buffers":[{"path":"doc.md","lines":["second"]}]}"#;
        let events: Vec<_> = read_checkpoints(&[first, first, second])
            .into_iter()
            .filter_map(|event| match event {
                SurfaceEvent::BuffersChanged(paths) => Some(paths),
                _ => None,
            })
            .collect();
        assert_eq!(events, vec![vec!["doc.md"]; 3]);
    }

    fn call(name: &str, arguments: Vec<Value>) -> Value {
        Value::Array(vec![Value::from(name), Value::Array(arguments)])
    }

    fn row_text(screen: &Screen, row: u16) -> String {
        let grid = screen.grid();
        grid.row(row)
            .unwrap()
            .iter()
            .map(|cell| cell.text)
            .collect()
    }

    #[test]
    fn grid_line_repeats_cells_and_carries_the_highlight_forward() {
        let mut screen = Screen::new(2, 6);
        screen.apply(&call(
            "hl_attr_define",
            vec![
                Value::from(3),
                Value::Map(vec![(Value::from("foreground"), Value::from(0x00ff_0000))]),
            ],
        ));
        screen.apply(&call(
            "grid_line",
            vec![
                Value::from(1),
                Value::from(0),
                Value::from(1),
                Value::Array(vec![
                    Value::Array(vec![Value::from("a"), Value::from(3)]),
                    Value::Array(vec![Value::from("b"), Value::from(0), Value::from(2)]),
                    Value::Array(vec![Value::from("c")]),
                ]),
            ],
        ));
        assert_eq!(row_text(&screen, 0), " abbc ");
        let grid = screen.grid();
        let row = grid.row(0).unwrap();
        assert_eq!(row[1].foreground, Rgb::new(0xff, 0, 0));
        assert_eq!(row[4].foreground, grid.default_foreground);
    }

    #[test]
    fn grid_scroll_moves_rows_up_and_down() {
        let mut screen = Screen::new(3, 1);
        for (row, text) in ["a", "b", "c"].into_iter().enumerate() {
            screen.apply(&call(
                "grid_line",
                vec![
                    Value::from(1),
                    Value::from(row),
                    Value::from(0),
                    Value::Array(vec![Value::Array(vec![Value::from(text)])]),
                ],
            ));
        }
        screen.grid_scroll(0, 3, 0, 1, 1);
        assert_eq!(
            (row_text(&screen, 0), row_text(&screen, 1)),
            ("b".to_owned(), "c".to_owned())
        );
        screen.grid_scroll(0, 3, 0, 1, -2);
        assert_eq!(row_text(&screen, 2), "b");
    }

    #[test]
    fn malformed_events_are_skipped() {
        let mut screen = Screen::new(2, 2);
        screen.apply(&call("grid_line", vec![Value::from("not a grid")]));
        screen.apply(&call(
            "grid_line",
            vec![Value::from(1), Value::from(99), Value::from(0), Value::Nil],
        ));
        screen.apply(&Value::from(7));
        assert_eq!(row_text(&screen, 0), "  ");
    }

    #[test]
    fn set_title_names_the_buffer_and_an_empty_one_clears_it() {
        let mut screen = Screen::new(2, 2);
        assert_eq!(screen.title, None);
        screen.apply(&call("set_title", vec![Value::from("main.rs")]));
        assert_eq!(screen.title.as_deref(), Some("main.rs"));
        screen.apply(&call("set_title", vec![Value::from(" ")]));
        assert_eq!(screen.title, None);
        // A malformed one changes nothing.
        screen.apply(&call("set_title", vec![Value::from("[No Name]")]));
        screen.apply(&call("set_title", vec![Value::from(3)]));
        assert_eq!(screen.title.as_deref(), Some("[No Name]"));
    }
}
