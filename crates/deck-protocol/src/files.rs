//! File operations run on the machine that owns the path. Clients never
//! parse a remote path using their own OS's separator or drive rules.
use crate::SurfaceId;
use serde::{Deserialize, Serialize};

/// A CLI copy is pinned to one verified root for the life of its link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyEntry {
    pub path: String,
    pub size: u64,
    pub digest: [u8; 32],
    pub executable: bool,
}

pub const COPY_PAGE: usize = 128;
pub const COPY_FILES: usize = 100_000;
pub const COPY_PATH_BYTES: usize = 16 * 1024 * 1024;

pub const CHUNK: usize = 512 * 1024;
pub const ASK_BYTES: u64 = 100 * 1024 * 1024;
/// Longest side in pixels of an expanded conversation preview.
pub const INLINE_IMAGE_EDGE: u32 = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub modified: Option<i64>,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Folder,
    Text,
    Image,
    Audio,
    Video,
    Pdf,
    Other,
    Link,
}

impl Kind {
    /// HTML remains editable text. Only explicit document links open it externally.
    #[must_use]
    pub fn of(name: &str) -> Self {
        let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
        match extension.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "png" | "bmp" | "webp" | "avif" | "gif" | "tiff" | "heic" => {
                Self::Image
            }
            "wav" | "mp3" | "ogg" | "m4a" | "flac" | "aiff" | "opus" => Self::Audio,
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" => Self::Video,
            "pdf" => Self::Pdf,
            "rs" | "toml" | "json" | "txt" | "md" | "js" | "ts" | "jsx" | "tsx" | "py" | "sh"
            | "cpp" | "h" | "c" | "css" | "html" | "htm" | "svg" | "xml" | "yaml" | "yml"
            | "lua" | "go" | "ps1" | "log" | "bat" | "cmd" | "lock" | "csv" | "ini" => Self::Text,
            _ => Self::Other,
        }
    }
    #[must_use]
    pub fn preview(self) -> bool {
        matches!(self, Self::Image | Self::Audio | Self::Video | Self::Pdf)
    }

    #[must_use]
    pub fn is_html(path: &str) -> bool {
        path.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm")
        })
    }

    /// The same extension check guards both ends of a temporary download.
    #[must_use]
    pub fn can_download_preview(path: &str) -> bool {
        Self::of(path).preview() || Self::is_html(path)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub path: String,
    pub breadcrumbs: Vec<(String, String)>,
    pub back: bool,
    pub forward: bool,
    pub entries: Vec<Entry>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Navigation {
    To(String),
    Back,
    Forward,
    Refresh,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileCommand {
    CopyStart {
        project: crate::control::Project,
        source: Option<String>,
    },
    CopyPage,
    CopyPlan(Vec<CopyEntry>),
    CopyRead(CopyEntry),
    CopyWrite(CopyEntry),

    Search(Option<crate::source::Query>),
    Preview {
        directory: String,
        path: String,
    },
    PreviewEditor(SurfaceId),
    Follow {
        surface: SurfaceId,
        path: String,
    },
    Document {
        surface: SurfaceId,
        known: Option<String>,
    },
    Asset {
        surface: SurfaceId,
        path: String,
    },
    Navigate(SurfaceId, Navigation),
    Browse {
        path: String,
        terminal: bool,
    },
    Resolve {
        directory: String,
        path: String,
    },
    Edit {
        path: String,
        line: u32,
        column: u32,
    },
    Create {
        directory: String,
        name: String,
        folder: bool,
    },
    Rename {
        directory: String,
        name: String,
        new_name: String,
    },
    Delete {
        directory: String,
        name: String,
    },
    List(String),
    Read {
        path: String,
        size: u64,
        preview: bool,
    },
    Next,
    Write {
        directory: String,
        name: String,
        size: u64,
    },
    Append(Vec<u8>),
    Finish,
    /// Bind a private interactive link to the directory of a live Files tab.
    FromFiles(SurfaceId),
    /// Record existing regular files for a single confirmation on this link.
    CheckTargets {
        directory: String,
        names: Vec<String>,
    },
    Replace {
        directory: String,
        name: String,
        size: u64,
    },
    /// Read a selection from the current folder or the tab's navigation history.
    CopySource {
        surface: SurfaceId,
        directory: String,
    },
    /// Bind a local, read-only link to the files supplied by the desktop.
    NativeSource(Vec<String>),
    /// Private destination for a cross-machine path paste. Only a complete
    /// copy is retained beyond the lifetime of the transfer connection.
    Temporary,
    KeepTemporary,
    /// Resolve checkout-relative names against the actual destination disk.
    Counterparts {
        project: String,
        worktree: String,
        paths: Vec<String>,
    },
    /// Returns one PNG in a `Reply::Chunk` from a non-interactive copy source.
    /// The long edge is bounded by `THUMBNAIL_EDGE` or `INLINE_IMAGE_EDGE`.
    ImagePreview {
        directory: String,
        path: String,
        expanded: bool,
    },
}
