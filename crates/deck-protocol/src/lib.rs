//! The messages between a Deck client and a host, and their framing.
//!
//! A host turns every surface it owns (a terminal, a Neovim instance) into
//! the same [`Grid`] of styled cells, so a client needs one renderer for all
//! of them. Keys travel to the host as [`Key`]s, which the host translates
//! for the surface they are aimed at. A client handles its local shortcuts
//! first, including leaving Ctrl+V to Neovim.
//!
//! Messages are encoded with postcard and travel encrypted, in frames,
//! over the Noise connection in [`secure`].

pub mod actions;
pub mod archive;
pub mod control;
pub mod data;
pub mod diagnostics;
pub mod discovery;
pub mod files;
pub mod frames;
pub mod git;
pub mod keepalive;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod live;
pub mod login;
pub mod overview;
pub mod palette;
pub mod patch;
pub mod paths;
pub mod quota;
pub mod release;
pub mod resources;
pub mod secure;
pub mod source;
pub mod sync;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod unit;
pub mod update;
pub mod upgrade;
pub mod walk;
pub mod worktree;

use serde::{Deserialize, Serialize};

/// Bumped whenever a message changes shape. A host refuses a client with a
/// different version, naming both, rather than misreading its messages.
pub const PROTOCOL_VERSION: u32 = 54;

/// Opt in to timestamped UI path measurements in the client and host logs.
#[must_use]
pub fn profiling() -> bool {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("DECK_PROFILE").as_deref() == Ok("1"));
    *ENABLED
}

/// The largest frame either side accepts from a paired machine, which holds
/// it in memory whole. It has room for one file of `MAX_FILE_BYTES`. A grid
/// for a 4K screen of small text is about 2 MB. Older hosts
/// accept 64 MiB.
pub const MAX_FRAME_BYTES: u32 = 320 * 1024 * 1024;

/// The largest single file a sync carries. Copies stream and have no limit.
pub const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;

/// The default address a client connects to: this machine's host.
pub const DEFAULT_ADDRESS: &str = "127.0.0.1:7711";

/// Where a host listens unless told otherwise: every interface, so other
/// machines can reach it. Only machines it is paired with are served.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:7711";

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceId(pub u64);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum SurfaceKind {
    /// A program in a terminal. `None` runs the host's default shell.
    Terminal {
        program: Option<String>,
        arguments: Vec<String>,
    },
    Neovim,
    Files,
    Git {
        module: Option<String>,
    },
    Markdown {
        path: String,
    },
    Output,
    Codex,
    Claude,
    /// A read-only view of one sub-agent of a native conversation. `parent`
    /// is the conversation's history key and `agent` the ID its live status
    /// reports. No process runs; the client reads the transcript.
    Subagent {
        parent: String,
        agent: String,
        title: String,
    },
}

impl SurfaceKind {
    #[must_use]
    pub fn native(&self) -> bool {
        matches!(self, Self::Codex | Self::Claude)
    }

    /// Checks a sub-agent view's fields, which arrive from a client.
    pub fn validate_subagent(parent: &str, agent: &str, title: &str) -> anyhow::Result<()> {
        let session = parent
            .strip_prefix("claude:")
            .or_else(|| parent.strip_prefix("codex:"));
        anyhow::ensure!(
            session.is_some_and(uuid_shaped)
                && !agent.is_empty()
                && agent.len() <= 64
                && agent
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
                && title.len() <= 512
                && !title.chars().any(char::is_control),
            "invalid sub-agent view"
        );
        Ok(())
    }
}

/// The canonical 8-4-4-4-12 hex form agents use for conversation IDs.
fn uuid_shaped(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SurfaceInfo {
    pub id: SurfaceId,
    pub kind: SurfaceKind,
    /// The text beside the tab's icon: what the program says it is doing,
    /// or the shell's name. Empty when the icon says it all.
    pub title: String,
    pub icon: SurfaceIcon,
    /// The folder the surface's program started in.
    pub directory: String,
    pub project: Option<String>,
    /// Whether its program is running. One that ended keeps its tab, and
    /// comes back with the host, until the tab is closed.
    pub running: bool,
}

/// What a tab's icon shows: the kind of surface, or which agent runs in it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceIcon {
    Terminal,
    ClaudeCode,
    Codex,
    Neovim,
    Files,
    Git,
    Markdown,
    Output,
    /// A read-only sub-agent view. Not an agent's icon: code across the
    /// tree treats Claude Code and Codex icons as live sessions that can
    /// chat, fork, restart and need confirmation to close.
    Subagent,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    /// The first message on a connection.
    Hello {
        protocol_version: u32,
        /// The connecting machine's name, shown when it asks to pair.
        machine: String,
        /// The pairing code this client already shows, while it waits to
        /// be approved and asks again. The host keeps that code while it
        /// is still waiting under it, so the person compares one code;
        /// otherwise it makes a new one from this connection's handshake.
        /// A background connection sends [`control::PAIRED_ONLY`] instead.
        shown_code: Option<String>,
    },
    /// Start a new surface on the host, in `directory`, or in the host
    /// user's home folder when `None` (a remote client's own folders mean
    /// nothing on the host). The host answers with `Opened`, or with
    /// `OpenFailed` when the surface cannot start.
    Open {
        kind: SurfaceKind,
        directory: Option<String>,
    },
    /// Start sending this surface's grid: a full one now, then each change.
    Attach {
        surface: SurfaceId,
    },
    Detach {
        surface: SurfaceId,
    },
    Key {
        surface: SurfaceId,
        key: Key,
    },
    Paste {
        surface: SurfaceId,
        text: String,
    },
    Resize {
        surface: SurfaceId,
        rows: u16,
        columns: u16,
    },
    Close {
        surface: SurfaceId,
    },
    /// Names the surface's tab, on every client and after restarts. An
    /// empty name gives the tab back its automatic name.
    Rename {
        surface: SurfaceId,
        name: String,
    },
    /// Pairs the machine that was shown this code. Only the host's own
    /// machine may send it.
    ApprovePairing {
        code: String,
    },
    /// Asks for the machines waiting to pair. Only the host's own machine
    /// may send it. Superseded by `ListPairings`; still answered for a
    /// `deck-host pairing` from before it.
    ListPairingRequests,
    // Variants below were appended without a protocol bump. That is safe
    // only for a request a peer sends once it knows the host has it, or one
    // only the host's own machine sends (its command-line tools, installed
    // with the host), as here: an older host fails to decode it (postcard
    // refuses an unknown variant, so nothing is misread) and closes the
    // connection, and the tool explains. Never append a message the host
    // pushes unasked without a bump: an older client would get it.
    /// Unpairs a machine, named or given by the start of its key as
    /// `ListPairings` shows it, and closes its connections. Only the host's
    /// own machine may send it.
    Unpair {
        machine: String,
    },
    /// Asks for the machines waiting to pair and the paired ones; answered
    /// with `Pairings`. Only the host's own machine may send it.
    ListPairings,
    /// Asks for every surface; answered with `Surfaces`. For `deck-host
    /// list`; only the host's own machine may send it.
    ListSurfaces,
    /// Asks for a surface's visible screen as text; answered with `Screen`.
    /// For `deck-host screen`; only the host's own machine may send it.
    SurfaceScreen {
        surface: SurfaceId,
    },
    // From here, protocol 8: a bump, unlike the variants just above, so a
    // client may send these to any host that welcomed it.
    /// Send a whole frame of this surface again: the client could not apply
    /// an update (a gap in `seq`, a size that does not match).
    Resync {
        surface: SurfaceId,
    },
    /// Move this client's view of a surface's scrollback: positive `lines`
    /// up into the history, negative down. Other clients' views are their
    /// own.
    Scroll {
        surface: SurfaceId,
        lines: i32,
    },
    /// Back to the live screen, below all the scrollback.
    ScrollToBottom {
        surface: SurfaceId,
    },
    /// A click inside the panel takes the same sizing priority as input,
    /// without sending a key or changing this client's scroll position.
    TakeSize {
        surface: SurfaceId,
    },
    Command(Box<control::Command>),
    EditorClick {
        surface: SurfaceId,
        row: u16,
        column: u16,
    },
    EditorScroll {
        surface: SurfaceId,
        top: u32,
    },
    /// A wheel over a cell. Shift+wheel sends Scroll directly instead.
    Wheel {
        surface: SurfaceId,
        lines: i32,
        row: u16,
        column: u16,
    },
}

/// A machine paired with the host.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PairedMachine {
    pub machine: String,
    /// The start of its key in hex, as the pairing tools show and take it.
    pub fingerprint: String,
    /// When it was paired, in Unix seconds.
    pub paired_at: u64,
}

/// A machine that asked to pair and has not been approved yet.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PairingRequest {
    pub code: String,
    pub machine: String,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HostMessage {
    /// The answer to `Hello`: every surface the host already has, so a client
    /// that restarts finds its tabs still running.
    Welcome {
        protocol_version: u32,
        surfaces: Vec<SurfaceInfo>,
    },
    /// The host will not talk to this client; the connection closes after it.
    Refused {
        reason: String,
    },
    Opened {
        surface: SurfaceInfo,
    },
    /// A surface's whole screen and its title, which its program may
    /// change: the first frame after `Attach` or `Resync`, and after a
    /// change of size. `seq` numbers the frames this client gets of this
    /// surface, so it can tell a gap.
    Grid {
        surface: SurfaceId,
        seq: u64,
        frame: frames::Frame,
        title: String,
    },
    /// A client closed the tab. Forget its screen and remove the tab.
    Closed {
        surface: SurfaceId,
    },
    /// A request that failed, in words for the person at the client.
    Error {
        message: String,
    },
    /// The host does not know this machine. It is approved on the host's
    /// machine with this code (`deck-host approve <code>`), which the client
    /// shows; the connection closes after it.
    PairingRequired {
        code: String,
    },
    PairingRequests {
        requests: Vec<PairingRequest>,
    },
    /// A request that worked, for the command-line tools.
    Done {
        message: String,
    },
    /// An `Open` the host could not carry out (its program would not start),
    /// in words for the person at the client, who sees it. Kept apart from
    /// `Error`, which may answer requests the person never made (a saved
    /// layout attaching to a surface that is gone) and only goes to the log.
    OpenFailed {
        message: String,
    },
    // Appended without a bump: sent only in answer to `ListPairings`, which
    // only a tool that knows it sends (see the note in `ClientMessage`).
    /// The answer to `ListPairings`.
    Pairings {
        requests: Vec<PairingRequest>,
        paired: Vec<PairedMachine>,
    },
    // Appended without a bump, like `Pairings`: each is sent only in answer
    // to the request named, which only a tool that knows it sends.
    /// The answer to `ListSurfaces`: every surface, as `Welcome` lists them.
    Surfaces {
        surfaces: Vec<SurfaceInfo>,
    },
    /// The answer to `SurfaceScreen`: the surface's visible screen, a line
    /// of text per row, trailing spaces trimmed.
    Screen {
        surface: SurfaceId,
        text: String,
    },
    // Protocol 8, pushed unasked, which is why it came with a bump.
    /// What changed on a surface's screen since the frame numbered `seq - 1`
    /// (`frames::Update`), and its title when that changed.
    GridUpdate {
        surface: SurfaceId,
        seq: u64,
        update: frames::Update,
        title: Option<String>,
    },
    /// The program exited on its own. Keep the tab and its last screen.
    Exited {
        surface: SurfaceId,
    },
    Reply(Box<Result<control::Reply, String>>),
    /// Project run metadata only. Viewers read log chunks separately.
    ProjectRun(Box<control::Job>),
    DocumentChanged {
        surface: SurfaceId,
        title: String,
    },
    Folder {
        surface: SurfaceId,
        title: String,
        listing: Box<files::Listing>,
    },
}

/// A key press, as the client's platform reported it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The key's name: a character (`"a"`), or a named key (`"enter"`,
    /// `"left"`, `"f5"`), lowercase.
    pub name: String,
    /// The text the key types with these modifiers, if any.
    pub text: Option<String>,
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    /// Cmd on macOS, the Windows key elsewhere.
    pub platform: bool,
}

/// One-based buffer lines visible in the active editor split.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub top: u32,
    pub bottom: u32,
    pub total: u32,
}

/// A surface's screen: rows of cells, each with resolved colors.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Grid {
    pub rows: u16,
    pub columns: u16,
    /// Row-major, `rows * columns` long.
    pub cells: Vec<Cell>,
    pub links: Vec<Hyperlink>,
    pub cursor: Option<Cursor>,
    pub viewport: Option<Viewport>,
    pub editor_path: Option<String>,
    pub default_foreground: Rgb,
    pub default_background: Rgb,
}

impl Grid {
    /// An empty grid of the given size, every cell a space.
    #[must_use]
    pub fn blank(rows: u16, columns: u16, foreground: Rgb, background: Rgb) -> Self {
        let cell = Cell {
            text: ' ',
            foreground,
            background,
            style: Style::empty(),
        };
        Self {
            rows,
            columns,
            cells: vec![cell; usize::from(rows) * usize::from(columns)],
            links: Vec::new(),
            cursor: None,
            viewport: None,
            editor_path: None,
            default_foreground: foreground,
            default_background: background,
        }
    }

    /// The cells of one row, or `None` past the last row or when the cells
    /// do not fill the grid (a malformed grid is drawn as far as it is valid).
    #[must_use]
    pub fn row(&self, row: u16) -> Option<&[Cell]> {
        let columns = usize::from(self.columns);
        let start = usize::from(row) * columns;
        self.cells.get(start..start + columns)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// The cell's character. The second cell of a wide character holds a
    /// space and `Style::WIDE_SPACER`.
    pub text: char,
    pub foreground: Rgb,
    pub background: Rgb,
    pub style: Style,
}

/// A terminal OSC 8 target, over a contiguous span of displayed cells.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Hyperlink {
    pub cells: std::ops::Range<usize>,
    pub uri: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl Rgb {
    #[must_use]
    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self { red, green, blue }
    }

    /// From `0xRRGGBB`, the form Neovim sends colors in.
    #[must_use]
    pub const fn from_packed(packed: u32) -> Self {
        let [_, red, green, blue] = packed.to_be_bytes();
        Self { red, green, blue }
    }
}

/// Cell attributes, as bits so a cell stays small on the wire.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style(u8);

impl Style {
    pub const BOLD: Self = Self(1);
    pub const ITALIC: Self = Self(1 << 1);
    pub const UNDERLINE: Self = Self(1 << 2);
    pub const STRIKETHROUGH: Self = Self(1 << 3);
    /// The right half of a wide character; draw nothing here.
    pub const WIDE_SPACER: Self = Self(1 << 4);
    /// Last cell of a terminal row that continues on the next row. Older
    /// renderers ignore this bit; older hosts leave it clear.
    pub const WRAPPED: Self = Self(1 << 5);
    /// Padding when a wide glyph only fits on the following row.
    pub const WRAP_PADDING: Self = Self(1 << 6);

    /// Only the flags that determine which text a selection copies.
    #[must_use]
    pub const fn layout(self) -> Self {
        Self(self.0 & (Self::WIDE_SPACER.0 | Self::WRAPPED.0 | Self::WRAP_PADDING.0))
    }

    /// Layout flags must not split a run of identically styled text.
    #[must_use]
    pub const fn appearance(self) -> Self {
        Self(self.0 & !self.layout().0)
    }

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub row: u16,
    pub column: u16,
    pub shape: CursorShape,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Bar,
    Underline,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_is_none_for_a_grid_whose_cells_are_short() {
        let mut grid = Grid::blank(2, 3, Rgb::default(), Rgb::default());
        grid.cells.truncate(4);
        assert!(grid.row(0).is_some());
        assert!(grid.row(1).is_none());
    }

    /// Peers of different versions exchange only `Hello` and `Refused`; every
    /// other message waits for the versions to match. So those two must
    /// encode the same in every version (postcard writes a variant's place,
    /// then its fields in order): `Hello` at 0 starting with its version,
    /// `Refused` at 1 starting with its reason.
    #[test]
    fn hello_and_refused_encode_as_every_version_reads_them() {
        let hello = postcard::to_stdvec(&ClientMessage::Hello {
            protocol_version: 6,
            machine: "m".to_owned(),
            shown_code: None,
        })
        .unwrap();
        assert_eq!(hello[..2], [0, 6]);
        let refused = postcard::to_stdvec(&HostMessage::Refused {
            reason: "r".to_owned(),
        })
        .unwrap();
        assert_eq!(refused, [1, 1, b'r']);
    }

    /// Protocol 7 added `OpenFailed` at this place. Within a version a place
    /// can move freely, but only with a version bump: a peer of the same
    /// version reads it here. Pinned so that adding a variant without a bump
    /// (as request-only ones are added) cannot shift it unnoticed.
    #[test]
    fn open_failed_keeps_its_place() {
        let bytes = postcard::to_stdvec(&HostMessage::OpenFailed {
            message: "m".to_owned(),
        })
        .unwrap();
        assert_eq!(bytes[0], 9);
    }
}
