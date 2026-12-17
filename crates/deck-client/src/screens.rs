//! Each surface's screen as the host's frames build it (`deck_protocol::frames`):
//! a whole `Grid` frame replaces it, and a `GridUpdate` applies only onto the
//! frame numbered just before it. When one cannot apply, the client asks for
//! a whole frame, once until it comes, since every update meanwhile is made
//! against a screen this client does not have either.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use deck_protocol::frames::{self, Frame, Update};
use deck_protocol::{Grid, SurfaceId};

#[derive(Default)]
pub(crate) struct Screens {
    grids: HashMap<SurfaceId, Arc<Grid>>,
    /// The number of the last frame applied to each surface's grid.
    seqs: HashMap<SurfaceId, u64>,
    /// Surfaces a whole frame has been asked for and not come yet.
    resyncing: HashSet<SurfaceId>,
}

/// What a frame did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Received {
    /// The screen changed: draw it.
    Changed,
    /// It could not apply: send `Resync`.
    AskForWholeFrame,
    /// It could not apply, and a whole frame is already on its way.
    Waiting,
}

impl Screens {
    pub(crate) fn grid(&self, surface: SurfaceId) -> Option<Arc<Grid>> {
        self.grids.get(&surface).cloned()
    }

    /// A new connection numbers its frames from the start, each surface's
    /// first a whole frame. The screens stay, so tabs keep drawing, except
    /// those closed while this client was offline.
    pub(crate) fn connected(&mut self, exists: impl Fn(SurfaceId) -> bool) {
        self.grids.retain(|id, _| exists(*id));
        self.seqs.clear();
        self.resyncing.clear();
    }

    pub(crate) fn remove(&mut self, surface: SurfaceId) {
        self.grids.remove(&surface);
        self.seqs.remove(&surface);
        self.resyncing.remove(&surface);
    }

    pub(crate) fn whole(&mut self, surface: SurfaceId, seq: u64, frame: &Frame) -> Received {
        let Some(grid) = frame.to_grid() else {
            tracing::warn!(surface = surface.0, "a frame that does not fill its size");
            return self.cannot_apply(surface);
        };
        self.resyncing.remove(&surface);
        self.seqs.insert(surface, seq);
        self.grids.insert(surface, Arc::new(grid));
        Received::Changed
    }

    pub(crate) fn update(&mut self, surface: SurfaceId, seq: u64, update: &Update) -> Received {
        // Only onto the frame it was made from: the one numbered just before
        // it, which a gap or a lost frame would not be. The number comes from
        // the host, so its successor is checked, never computed with `+`.
        let follows = self
            .seqs
            .get(&surface)
            .is_some_and(|last| last.checked_add(1) == Some(seq));
        let applied = follows
            && self
                .grids
                .get_mut(&surface)
                .is_some_and(|grid| frames::apply(Arc::make_mut(grid), update).is_ok());
        if !applied {
            return self.cannot_apply(surface);
        }
        self.seqs.insert(surface, seq);
        Received::Changed
    }

    fn cannot_apply(&mut self, surface: SurfaceId) -> Received {
        if self.resyncing.insert(surface) {
            tracing::debug!(surface = surface.0, "asking for a whole frame");
            Received::AskForWholeFrame
        } else {
            Received::Waiting
        }
    }
}

#[cfg(test)]
mod tests {
    use deck_protocol::frames::RowUpdate;
    use deck_protocol::{Cell, Rgb, Style};

    use super::*;

    const SURFACE: SurfaceId = SurfaceId(1);

    fn screen(text: char) -> Grid {
        let mut grid = Grid::blank(2, 3, Rgb::new(9, 9, 9), Rgb::new(0, 0, 0));
        grid.cells[0].text = text;
        grid
    }

    /// The update that turns `screen(from)` into `screen(to)`.
    fn update(from: char, to: char) -> Update {
        frames::diff(&screen(from), &screen(to)).expect("same size")
    }

    fn first_cell(screens: &Screens) -> char {
        screens.grid(SURFACE).expect("a screen").cells[0].text
    }

    #[test]
    fn updates_apply_in_sequence_and_a_gap_asks_for_a_whole_frame_once() {
        let mut screens = Screens::default();
        assert_eq!(
            screens.whole(SURFACE, 1, &Frame::of(&screen('a'))),
            Received::Changed
        );
        assert_eq!(
            screens.update(SURFACE, 2, &update('a', 'b')),
            Received::Changed
        );
        assert_eq!(first_cell(&screens), 'b');
        // Frame 3 never came: 4 is made against a screen this one lacks.
        assert_eq!(
            screens.update(SURFACE, 4, &update('c', 'd')),
            Received::AskForWholeFrame
        );
        assert_eq!(
            screens.update(SURFACE, 5, &update('d', 'e')),
            Received::Waiting
        );
        assert_eq!(first_cell(&screens), 'b');
        // The whole frame numbers on from wherever the host is.
        assert_eq!(
            screens.whole(SURFACE, 6, &Frame::of(&screen('f'))),
            Received::Changed
        );
        assert_eq!(
            screens.update(SURFACE, 7, &update('f', 'g')),
            Received::Changed
        );
        assert_eq!(first_cell(&screens), 'g');
    }

    #[test]
    fn an_update_that_does_not_fit_asks_and_leaves_the_screen() {
        let mut screens = Screens::default();
        screens.whole(SURFACE, 1, &Frame::of(&screen('a')));
        let past_the_end = Update {
            links: None,
            scroll: 0,
            rows: vec![RowUpdate {
                row: 9,
                runs: frames::encode_runs(
                    &[Cell {
                        text: 'x',
                        foreground: Rgb::new(0, 0, 0),
                        background: Rgb::new(0, 0, 0),
                        style: Style::empty(),
                    }; 3],
                ),
            }],
            cursor: None,
            viewport: None,
        };
        assert_eq!(
            screens.update(SURFACE, 2, &past_the_end),
            Received::AskForWholeFrame
        );
        assert_eq!(first_cell(&screens), 'a');
        // An update before any whole frame has nothing to apply to.
        assert_eq!(
            screens.update(SurfaceId(2), 1, &update('a', 'b')),
            Received::AskForWholeFrame
        );
    }

    #[test]
    fn a_new_connection_starts_the_numbers_over() {
        let mut screens = Screens::default();
        screens.whole(SURFACE, 40, &Frame::of(&screen('a')));
        screens.update(SURFACE, 42, &update('a', 'b'));
        screens.connected(|_| true);
        // Asked again on the new connection, and the old numbers are gone.
        assert_eq!(
            screens.update(SURFACE, 41, &update('a', 'b')),
            Received::AskForWholeFrame
        );
        assert_eq!(first_cell(&screens), 'a');
    }

    #[test]
    fn closing_a_tab_or_missing_it_on_reconnect_discards_its_screen() {
        let mut screens = Screens::default();
        let other = SurfaceId(2);
        for surface in [SURFACE, other] {
            screens.whole(surface, 1, &Frame::of(&screen('a')));
        }
        screens.connected(|id| id == SURFACE);
        assert!(screens.grid(other).is_none());
        assert_eq!(first_cell(&screens), 'a');
        screens.remove(SURFACE);
        assert!(screens.grid(SURFACE).is_none());
    }

    #[test]
    fn the_largest_number_is_followed_by_nothing() {
        let mut screens = Screens::default();
        screens.whole(SURFACE, u64::MAX, &Frame::of(&screen('a')));
        assert_eq!(
            screens.update(SURFACE, 0, &update('a', 'b')),
            Received::AskForWholeFrame
        );
    }
}
