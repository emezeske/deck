//! What the host owns and serves: a surface is anything that draws a grid and
//! takes keys.

use std::sync::mpsc::Sender;

use deck_protocol::{Grid, Key, SurfaceId, SurfaceInfo};

pub(crate) trait Surface: Send + Sync {
    fn info(&self) -> SurfaceInfo;
    fn snapshot(&self) -> Grid;
    fn key(&self, key: &Key) -> anyhow::Result<()>;
    fn paste(&self, text: &str) -> anyhow::Result<()>;
    fn resize(&self, rows: u16, columns: u16) -> anyhow::Result<()>;
    /// Ends the surface's process. Its reader then reports `Exited`.
    fn close(&self);
    /// The output to save for a restart, if it changed since the last call.
    fn unsaved_output(&self) -> Option<String> {
        None
    }
}

/// How a surface tells the host something happened, from its own threads.
pub(crate) enum SurfaceEvent {
    /// The grid changed; clients attached to it should get a new one.
    Changed(SurfaceId),
    /// The surface's process ended; it is gone.
    Exited(SurfaceId),
}

/// A surface's handle on the host's event channel.
#[derive(Clone)]
pub(crate) struct Notifier {
    pub(crate) surface: SurfaceId,
    pub(crate) events: Sender<SurfaceEvent>,
}

impl Notifier {
    pub(crate) fn changed(&self) {
        // The host only drops the receiver when it is shutting down, when
        // there is nobody left to tell.
        if self
            .events
            .send(SurfaceEvent::Changed(self.surface))
            .is_err()
        {
            tracing::debug!(surface = self.surface.0, "change after the host stopped");
        }
    }

    pub(crate) fn exited(&self) {
        if self
            .events
            .send(SurfaceEvent::Exited(self.surface))
            .is_err()
        {
            tracing::debug!(surface = self.surface.0, "exit after the host stopped");
        }
    }
}

/// Clamps a client's requested size to what a surface can be: at least one
/// cell each way, and small enough that a grid stays well under the frame
/// limit.
pub(crate) fn clamp_size(rows: u16, columns: u16) -> (u16, u16) {
    (rows.clamp(1, 1000), columns.clamp(1, 1000))
}
