//! What each client is shown of each surface it attached, and the frames
//! that keep it up to date.
//!
//! Frames are pulled, not pushed. When a surface changes, the publisher only
//! marks it dirty in each attached client's `ClientViews` and wakes that
//! client's writer, at most once per pending wake. The writer, when it is
//! ready to write (a blocking socket write is the backpressure), takes the
//! current screen of each dirty surface, diffs it against the last frame it
//! sent that client (`deck_protocol::frames`), and sends that. A client
//! slower than its surfaces change gets fewer frames that each jump further,
//! never a backlog, and the host keeps one screen per attached surface per
//! client.
//!
//! Each view also has its own place in the surface's scrollback, so one
//! client can read the history while another watches the live screen.
//!
//! Locks: a `ClientViews` lock is taken alone, or with only a surface's own
//! lock inside it (its snapshot). The publisher marks views after letting go
//! of the clients map, and the writer looks a surface up before locking its
//! views, so the surfaces, clients and views locks never wait on each other
//! in a cycle.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use deck_protocol::frames::{self, Frame};
use deck_protocol::{Grid, HostMessage, SurfaceId};

use crate::surface::{ScrollPlace, Surface};

/// One client's view of one surface.
#[derive(Default)]
struct View {
    /// This client's panel dimensions, independent of the shared grid.
    size: Option<(u16, u16)>,
    /// The screen this client last got, which the next update applies to;
    /// `None` when it needs a whole frame (just attached, or resyncing).
    baseline: Option<Grid>,
    title: Option<String>,
    /// The number of the last frame sent.
    seq: u64,
    /// Where in the scrollback the view is, settled when each frame is
    /// taken, so a view up in the history stays on the same lines as output
    /// pushes more into it.
    place: ScrollPlace,
}

#[derive(Default)]
struct State {
    views: HashMap<SurfaceId, View>,
    dirty: BTreeSet<SurfaceId>,
}

/// A client's views of the surfaces it attached.
#[derive(Default)]
pub(crate) struct ClientViews {
    state: Mutex<State>,
    /// Whether a wake is already queued for the client's writer, so changes
    /// coming faster than it writes queue one wake, not one per change.
    wake_pending: AtomicBool,
}

impl ClientViews {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts showing a surface, with a whole frame first.
    pub(crate) fn attach(&self, surface: SurfaceId) {
        let mut state = self.lock();
        state.views.insert(surface, View::default());
        state.dirty.insert(surface);
    }

    pub(crate) fn detach(&self, surface: SurfaceId) {
        let mut state = self.lock();
        state.views.remove(&surface);
        state.dirty.remove(&surface);
    }

    pub(crate) fn set_size(&self, surface: SurfaceId, size: (u16, u16)) {
        if let Some(view) = self.lock().views.get_mut(&surface) {
            view.size = Some(size);
        }
    }

    pub(crate) fn size(&self, surface: SurfaceId) -> Option<(u16, u16)> {
        self.lock().views.get(&surface)?.size
    }

    pub(crate) fn shows(&self, surface: SurfaceId) -> bool {
        self.lock().views.contains_key(&surface)
    }

    /// Marks a surface changed; returns whether this client shows it (and so
    /// its writer needs a wake).
    pub(crate) fn changed(&self, surface: SurfaceId) -> bool {
        let mut state = self.lock();
        if !state.views.contains_key(&surface) {
            return false;
        }
        state.dirty.insert(surface);
        true
    }

    /// Sends a whole frame next, for a client that could not apply an update.
    pub(crate) fn resync(&self, surface: SurfaceId) -> bool {
        self.update_view(surface, |view| view.baseline = None)
    }

    /// Moves the view `lines` up into the scrollback (down when negative);
    /// clamped to the history when the next frame is taken.
    pub(crate) fn scroll(&self, surface: SurfaceId, lines: i32) -> bool {
        self.update_view(surface, |view| {
            let lines = isize::try_from(lines).unwrap_or(0);
            view.place.offset = view.place.offset.saturating_add_signed(lines);
        })
    }

    /// Back to the live screen; returns whether the view was elsewhere.
    pub(crate) fn to_bottom(&self, surface: SurfaceId) -> bool {
        let mut state = self.lock();
        let Some(view) = state.views.get_mut(&surface) else {
            return false;
        };
        if view.place.offset == 0 {
            return false;
        }
        view.place.offset = 0;
        state.dirty.insert(surface);
        true
    }

    fn update_view(&self, surface: SurfaceId, change: impl FnOnce(&mut View)) -> bool {
        let mut state = self.lock();
        let Some(view) = state.views.get_mut(&surface) else {
            return false;
        };
        change(view);
        state.dirty.insert(surface);
        true
    }

    /// Claims the wake: true when the caller should queue one (none is
    /// pending yet).
    pub(crate) fn claim_wake(&self) -> bool {
        !self.wake_pending.swap(true, Ordering::AcqRel)
    }

    /// The surfaces to send frames of, taking them out of the dirty set and
    /// letting a change from now on queue a new wake.
    pub(crate) fn take_dirty(&self) -> Vec<SurfaceId> {
        self.wake_pending.store(false, Ordering::Release);
        let mut state = self.lock();
        std::mem::take(&mut state.dirty).into_iter().collect()
    }

    /// The message that brings this client's view of `surface` up to date
    /// with `source` titled `title`, or `None` when nothing it shows changed
    /// (or it no longer shows the surface).
    pub(crate) fn frame(
        &self,
        surface: SurfaceId,
        source: &dyn Surface,
        title: &str,
    ) -> Option<HostMessage> {
        let mut state = self.lock();
        let view = state.views.get_mut(&surface)?;
        let mut grid = source.snapshot_scrolled(&mut view.place);
        if view.place.offset > 0 {
            // The history has no cursor, and one drawn there would mislead.
            grid.cursor = None;
        }
        let title_changed = view.title.as_deref() != Some(title);
        view.seq += 1;
        let message = if let Some(update) = view
            .baseline
            .as_ref()
            .and_then(|base| frames::diff(base, &grid))
        {
            let unchanged = update.scroll == 0
                && update.links.is_none()
                && update.rows.is_empty()
                && view.baseline.as_ref().is_some_and(|base| {
                    base.cursor == grid.cursor && base.viewport == grid.viewport
                });
            if unchanged && !title_changed {
                // Nothing sent, so the number is not used up.
                view.seq -= 1;
                return None;
            }
            HostMessage::GridUpdate {
                surface,
                seq: view.seq,
                update,
                title: title_changed.then(|| title.to_owned()),
            }
        } else {
            HostMessage::Grid {
                surface,
                seq: view.seq,
                frame: Frame::of(&grid),
                title: title.to_owned(),
            }
        };
        view.baseline = Some(grid);
        view.title = Some(title.to_owned());
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use deck_protocol::{Key, Rgb, SurfaceIcon, SurfaceInfo, SurfaceKind};

    use super::*;

    const SURFACE: SurfaceId = SurfaceId(1);

    /// A surface with `history` lines of scrollback: line `n` from the
    /// bottom of the whole buffer shows `n` in its first cell.
    struct Lines {
        rows: u16,
        history: std::sync::atomic::AtomicUsize,
    }

    impl Lines {
        fn new(rows: u16, history: usize) -> Self {
            Self {
                rows,
                history: history.into(),
            }
        }
    }

    impl Surface for Lines {
        fn info(&self) -> SurfaceInfo {
            SurfaceInfo {
                id: SURFACE,
                kind: SurfaceKind::Neovim,
                title: String::new(),
                icon: SurfaceIcon::Terminal,
                directory: String::new(),
                project: None,
                running: true,
            }
        }

        fn snapshot(&self) -> Grid {
            self.snapshot_scrolled(&mut ScrollPlace::default())
        }

        fn snapshot_scrolled(&self, place: &mut ScrollPlace) -> Grid {
            let history = self.history.load(Ordering::Relaxed);
            let offset = place.settle(history);
            let mut grid = Grid::blank(self.rows, 4, Rgb::new(9, 9, 9), Rgb::new(0, 0, 0));
            for row in 0..usize::from(self.rows) {
                // Lines counted from the top of the whole buffer.
                let line = history - offset + row;
                grid.cells[row * 4].text =
                    char::from_digit(u32::try_from(line % 10).unwrap(), 10).unwrap();
            }
            grid
        }

        fn key(&self, _: &Key) -> anyhow::Result<()> {
            Ok(())
        }

        fn paste(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn resize(&self, _: u16, _: u16) -> anyhow::Result<()> {
            Ok(())
        }

        fn close(&self) {}
    }

    fn first_cell(message: &HostMessage) -> char {
        match message {
            HostMessage::Grid { frame, .. } => frame.to_grid().unwrap().cells[0].text,
            other => panic!("expected a whole frame, got {other:?}"),
        }
    }

    #[test]
    fn a_view_gets_a_whole_frame_then_only_changes_then_nothing() {
        let views = ClientViews::default();
        let source = Lines::new(3, 0);
        views.attach(SURFACE);
        assert_eq!(views.take_dirty(), vec![SURFACE]);
        assert!(matches!(
            views.frame(SURFACE, &source, "t"),
            Some(HostMessage::Grid { seq: 1, .. })
        ));
        // Output scrolls one line: an update, numbered on.
        source.history.store(1, Ordering::Relaxed);
        assert!(views.changed(SURFACE));
        let Some(HostMessage::GridUpdate {
            seq: 2,
            update,
            title: None,
            ..
        }) = views.frame(SURFACE, &source, "t")
        else {
            panic!("expected an update");
        };
        assert_eq!((update.scroll, update.rows.len()), (1, 1));
        assert_eq!(views.frame(SURFACE, &source, "t"), None);
        // A new title alone is worth an update.
        assert!(matches!(
            views.frame(SURFACE, &source, "u"),
            Some(HostMessage::GridUpdate { title: Some(_), .. })
        ));
        assert!(views.resync(SURFACE));
        assert!(matches!(
            views.frame(SURFACE, &source, "u"),
            Some(HostMessage::Grid { .. })
        ));
    }

    #[test]
    fn a_scrolled_view_stays_on_its_lines_as_output_arrives_until_it_returns() {
        let views = ClientViews::default();
        let source = Lines::new(3, 10);
        views.attach(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '0'
        );
        // Up 4 lines: the top row is line 10 - 4 = 6.
        assert!(views.scroll(SURFACE, 4));
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '6'
        );
        // Five more lines of output: the view still starts at line 6.
        source.history.store(15, Ordering::Relaxed);
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '6'
        );
        // Scrolling past the top stops at the first line.
        views.scroll(SURFACE, 1_000);
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '0'
        );
        assert!(views.to_bottom(SURFACE));
        assert!(!views.to_bottom(SURFACE));
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '5'
        );
    }

    #[test]
    fn a_scrolled_view_stays_on_its_lines_when_a_taller_screen_takes_some_back() {
        let views = ClientViews::default();
        let source = Lines::new(3, 10);
        views.attach(SURFACE);
        // Scrolled before its first frame: 4 lines up from the bottom as it
        // is, not moved further by the scrollback the view never saw grow.
        assert!(views.scroll(SURFACE, 4));
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '6'
        );
        // A taller screen pulls 3 lines out of the scrollback onto itself:
        // line 6 is now only 1 line up.
        source.history.store(7, Ordering::Relaxed);
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '6'
        );
        // Far up, the arithmetic saturates rather than overflowing.
        views.scroll(SURFACE, i32::MAX);
        source.history.store(20, Ordering::Relaxed);
        views.resync(SURFACE);
        assert_eq!(
            first_cell(&views.frame(SURFACE, &source, "t").unwrap()),
            '0'
        );
    }

    #[test]
    fn changes_faster_than_the_writer_queue_one_wake() {
        let views = ClientViews::default();
        views.attach(SURFACE);
        let wakes = (0..1_000)
            .filter(|_| views.changed(SURFACE) && views.claim_wake())
            .count();
        assert_eq!(wakes, 1);
        assert_eq!(views.take_dirty(), vec![SURFACE]);
        // Taken: the next change wakes the writer again.
        assert!(views.changed(SURFACE) && views.claim_wake());
    }

    #[test]
    fn a_surface_not_attached_is_neither_marked_nor_framed() {
        let views = ClientViews::default();
        let source = Lines::new(2, 0);
        assert!(!views.changed(SURFACE));
        assert_eq!(views.frame(SURFACE, &source, "t"), None);
        views.attach(SURFACE);
        views.detach(SURFACE);
        assert_eq!(views.take_dirty(), Vec::new());
    }
}
