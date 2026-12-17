//! The messages between a Deck client and a host, and their framing.
//!
//! A host turns every surface it owns (a terminal, a Neovim instance) into
//! the same [`Grid`] of styled cells, so a client needs one renderer for all
//! of them. Keys travel to the host as [`Key`]s, which the host translates
//! for the surface they are aimed at: a client never needs to know whether a
//! tab is a terminal or an editor.
//!
//! Each message is a frame: a little-endian `u32` byte length, then the
//! message in postcard.

pub mod paths;
pub mod secure;

use std::io::{Read, Write};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

/// Bumped whenever a message changes shape. A host refuses a client with a
/// different version, naming both, rather than misreading its messages.
pub const PROTOCOL_VERSION: u32 = 5;

/// The largest frame either side accepts. A grid for a 4K screen of small
/// text is about 2 MB; anything far beyond that is a corrupt length.
pub const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

/// The default address a host listens on and a client connects to.
pub const DEFAULT_ADDRESS: &str = "127.0.0.1:7711";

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
}

/// What a tab's icon shows: the kind of surface, or which agent runs in it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceIcon {
    Terminal,
    ClaudeCode,
    Codex,
    Neovim,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    /// The first message on a connection.
    Hello {
        protocol_version: u32,
    },
    /// Start a new surface in a folder on the host. The host answers with
    /// `Opened`.
    Open {
        kind: SurfaceKind,
        directory: String,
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
    /// A surface's screen, and its title, which its program may change.
    Grid {
        surface: SurfaceId,
        grid: Grid,
        title: String,
    },
    Closed {
        surface: SurfaceId,
    },
    /// A request that failed, in words for the person at the client.
    Error {
        message: String,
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

/// A surface's screen: rows of cells, each with resolved colors.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Grid {
    pub rows: u16,
    pub columns: u16,
    /// Row-major, `rows * columns` long.
    pub cells: Vec<Cell>,
    pub cursor: Option<Cursor>,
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
            cursor: None,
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

/// Writes one framed message and flushes it.
pub fn write_frame<T: Serialize>(writer: &mut impl Write, message: &T) -> anyhow::Result<()> {
    let bytes = postcard::to_stdvec(message).context("encoding a message")?;
    let length = u32::try_from(bytes.len())
        .ok()
        .filter(|length| *length <= MAX_FRAME_BYTES)
        .with_context(|| format!("a {}-byte message is over the frame limit", bytes.len()))?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Reads one framed message. `Ok(None)` when the other side closed the
/// connection cleanly between frames.
pub fn read_frame<T: for<'de> Deserialize<'de>>(
    reader: &mut impl Read,
) -> anyhow::Result<Option<T>> {
    let mut length = [0_u8; 4];
    match reader.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error).context("reading a frame's length"),
    }
    let length = u32::from_le_bytes(length);
    if length > MAX_FRAME_BYTES {
        bail!("a frame claims {length} bytes, over the {MAX_FRAME_BYTES}-byte limit");
    }
    let mut bytes = vec![0_u8; length as usize];
    reader
        .read_exact(&mut bytes)
        .context("reading a frame's body")?;
    let message = postcard::from_bytes(&bytes).context("decoding a message")?;
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_survives_a_frame_round_trip() {
        let message = HostMessage::Grid {
            surface: SurfaceId(7),
            grid: Grid::blank(2, 3, Rgb::new(1, 2, 3), Rgb::new(4, 5, 6)),
            title: "Shell".to_owned(),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        let decoded: Option<HostMessage> = read_frame(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, Some(message));
    }

    #[test]
    fn a_closed_connection_between_frames_is_not_an_error() {
        let decoded: Option<HostMessage> = read_frame(&mut [].as_slice()).unwrap();
        assert_eq!(decoded, None);
    }

    #[test]
    fn an_oversized_length_is_refused_without_allocating_it() {
        let bytes = (MAX_FRAME_BYTES + 1).to_le_bytes();
        let result: anyhow::Result<Option<HostMessage>> = read_frame(&mut bytes.as_slice());
        assert!(result.unwrap_err().to_string().contains("over the"));
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let mut bytes = 3_u32.to_le_bytes().to_vec();
        bytes.extend([0xff, 0xff, 0xff]);
        let result: anyhow::Result<Option<ClientMessage>> = read_frame(&mut bytes.as_slice());
        assert!(result.is_err());
    }

    #[test]
    fn row_is_none_for_a_grid_whose_cells_are_short() {
        let mut grid = Grid::blank(2, 3, Rgb::default(), Rgb::default());
        grid.cells.truncate(4);
        assert!(grid.row(0).is_some());
        assert!(grid.row(1).is_none());
    }
}
