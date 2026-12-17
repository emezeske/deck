//! A selection belongs to one view of a grid. Positions are boundaries
//! between cells, in row-major order, with an exclusive end.
use crate::grid_view::CellSize;
use deck_protocol::{Cell, Grid, Style};
use gpui_kit::{Bounds, Pixels, Point};
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) cell: CellSize,
}

#[derive(Clone, Copy)]
enum Unit {
    Character,
    Word,
    Line,
}

pub(crate) struct Selection {
    grid: Arc<Grid>,
    anchor: Range<usize>,
    range: Range<usize>,
    unit: Unit,
    pub(crate) dragging: bool,
}

// Older hosts conceal text only by setting its color to its background.
fn visible_char(cell: &Cell) -> char {
    if cell.foreground == cell.background {
        ' '
    } else {
        cell.text
    }
}

impl Geometry {
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "saturating conversion clamps the pointer to cell coordinates"
    )]
    pub(crate) fn cell_at(self, position: Point<Pixels>) -> (u16, u16) {
        let offset = position - self.bounds.origin;
        (
            (offset.y / self.cell.height) as u16,
            (offset.x / self.cell.width) as u16,
        )
    }

    fn hit(self, grid: &Grid, position: Point<Pixels>, unit: Unit) -> Range<usize> {
        let columns = usize::from(grid.columns);
        let offset = position - self.bounds.origin;
        let x = offset.x / self.cell.width;
        let y = offset.y / self.cell.height;
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "saturating casts clamp positions outside the grid to its edges"
        )]
        let (row, column) = (
            (y.floor() as usize).min(usize::from(grid.rows) - 1),
            (x.floor() as usize).min(columns - 1),
        );
        let start = row * columns;
        let end = start + columns;
        if matches!(unit, Unit::Line) {
            return start..end;
        }
        let mut index = start + column;
        let spacer = |i: usize| grid.cells[i].style.contains(Style::WIDE_SPACER);
        if index > start && spacer(index) {
            index -= 1;
        }
        if matches!(unit, Unit::Character) {
            let wide = index + 1 < end && spacer(index + 1);
            let width = if wide { 2 } else { 1 };
            let left = f32::from(u16::try_from(index - start).expect("column fits grid width"));
            if x >= left + if wide { 1.0 } else { 0.5 } {
                index += width;
            }
            return index..index;
        }
        let class = |i: usize| {
            let i = if i > start && spacer(i) { i - 1 } else { i };
            let c = visible_char(&grid.cells[i]);
            (c.is_whitespace(), c.is_alphanumeric() || c == '_')
        };
        let same = |i: usize| class(i) == class(index);
        let mut word = index..index + 1;
        while word.start > start && same(word.start - 1) {
            word.start -= 1;
        }
        while word.end < end && same(word.end) {
            word.end += 1;
        }
        word
    }
}

impl Selection {
    pub(crate) fn begin(
        grid: Arc<Grid>,
        geometry: Geometry,
        position: Point<Pixels>,
        clicks: usize,
    ) -> Option<Self> {
        if grid.columns == 0
            || grid.rows == 0
            || grid.cells.len() != usize::from(grid.columns) * usize::from(grid.rows)
        {
            return None;
        }
        let unit = match clicks {
            0 | 1 => Unit::Character,
            2 => Unit::Word,
            _ => Unit::Line,
        };
        let anchor = geometry.hit(&grid, position, unit);
        Some(Self {
            grid,
            range: anchor.clone(),
            anchor,
            unit,
            dragging: true,
        })
    }

    pub(crate) fn extend(&mut self, geometry: Geometry, position: Point<Pixels>) -> bool {
        let hit = geometry.hit(&self.grid, position, self.unit);
        let range = self.anchor.start.min(hit.start)..self.anchor.end.max(hit.end);
        let changed = range != self.range;
        self.range = range;
        changed
    }

    pub(crate) fn range(&self) -> Range<usize> {
        self.range.clone()
    }

    pub(crate) fn resume(&mut self, grid: Arc<Grid>) {
        self.grid = grid;
        self.dragging = true;
    }

    /// A color change must not turn Ctrl+C into an interrupt. Keep the
    /// selection while its text and layout stay the same.
    pub(crate) fn matches(&self, grid: &Grid) -> bool {
        if self.grid.columns != grid.columns
            || self.grid.rows != grid.rows
            || self.grid.cells.len() != grid.cells.len()
        {
            return false;
        }
        let previous = &self.grid.cells[self.range.clone()];
        let current = &grid.cells[self.range.clone()];
        previous.iter().zip(current).all(|(a, b)| {
            visible_char(a) == visible_char(b) && a.style.layout() == b.style.layout()
        })
    }

    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        let columns = usize::from(self.grid.columns);
        let mut start = self.range.start;
        while start < self.range.end {
            let next_row = start - start % columns + columns;
            let end = next_row.min(self.range.end);
            for cell in &self.grid.cells[start..end] {
                if !cell.style.contains(Style::WIDE_SPACER)
                    && !cell.style.contains(Style::WRAP_PADDING)
                {
                    text.push(visible_char(cell));
                }
            }
            if end == next_row && !self.grid.cells[end - 1].style.contains(Style::WRAPPED) {
                text.truncate(text.trim_end_matches(' ').len());
                if end < self.range.end {
                    text.push('\n');
                }
            }
            start = end;
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::{Rgb, palette};
    use gpui_kit::{point, px, size};

    fn geometry() -> Geometry {
        Geometry {
            bounds: Bounds::new(point(px(20.), px(40.)), size(px(60.), px(60.))),
            cell: CellSize {
                width: px(10.),
                height: px(20.),
            },
        }
    }

    fn grid() -> Grid {
        let mut grid = Grid::blank(3, 6, palette::FOREGROUND, palette::BACKGROUND);
        for (cell, text) in grid.cells.iter_mut().zip("abc de漢 !   last  ".chars()) {
            cell.text = text;
        }
        grid.cells[5].style = Style::WRAPPED;
        grid.cells[7].style = Style::WIDE_SPACER;
        grid
    }

    #[test]
    fn dragging_in_either_direction_preserves_only_hard_breaks_and_whole_glyphs() {
        let grid = Arc::new(grid());
        let start = point(px(29.), px(44.));
        let end = point(px(1000.), px(110.));
        for (a, b) in [(start, end), (end, start)] {
            let mut selection = Selection::begin(grid.clone(), geometry(), a, 1).unwrap();
            assert!(selection.range().is_empty());
            selection.extend(geometry(), b);
            assert_eq!(selection.text(), "bc de漢!\nlast");
            selection.extend(geometry(), a);
            assert!(selection.range().is_empty());
        }
        let mut wide = Selection::begin(grid, geometry(), point(px(28.), px(61.)), 1).unwrap();
        wide.extend(geometry(), point(px(31.), px(61.)));
        assert_eq!(wide.range(), 6..8);
        assert_eq!(wide.text(), "漢");
    }

    #[test]
    fn wide_wrap_padding_is_not_a_space_in_the_copied_command() {
        let mut grid = grid();
        grid.cells[5].text = ' ';
        grid.cells[5].style = Style::WRAPPED.with(Style::WRAP_PADDING);
        let mut selection =
            Selection::begin(Arc::new(grid), geometry(), point(px(21.), px(41.)), 1).unwrap();
        selection.extend(geometry(), point(px(51.), px(65.)));
        assert_eq!(selection.text(), "abc d漢!");
    }

    #[test]
    fn word_and_line_drags_extend_by_the_original_unit() {
        let grid = Arc::new(grid());
        let mut word =
            Selection::begin(grid.clone(), geometry(), point(px(32.), px(65.)), 2).unwrap();
        assert_eq!(word.text(), "漢");
        word.extend(geometry(), point(px(42.), px(65.)));
        assert_eq!(word.text(), "漢!");
        let mut line = Selection::begin(grid, geometry(), point(px(45.), px(85.)), 3).unwrap();
        assert_eq!(line.text(), "last");
        line.extend(geometry(), point(px(-90.), px(65.)));
        assert_eq!(line.text(), "漢!\nlast");
    }

    #[test]
    fn concealed_cells_from_older_hosts_are_not_copied() {
        let mut grid = grid();
        let point = point(px(21.), px(41.));
        let visible = Selection::begin(Arc::new(grid.clone()), geometry(), point, 3).unwrap();
        grid.cells[1].foreground = grid.cells[1].background;
        let hidden = Selection::begin(Arc::new(grid.clone()), geometry(), point, 3).unwrap();
        assert_eq!(hidden.text(), "a c de");
        assert!(!visible.matches(&grid));
    }

    #[test]
    fn repainting_selected_text_keeps_it_selected_until_its_layout_changes() {
        let mut grid = grid();
        let line = Selection::begin(
            Arc::new(grid.clone()),
            geometry(),
            point(px(21.), px(41.)),
            3,
        )
        .unwrap();
        grid.cells[0].foreground = Rgb::new(1, 2, 3);
        grid.cells[1].style = Style::BOLD;
        assert!(line.matches(&grid));
        grid.cells[5].style = Style::empty();
        assert!(!line.matches(&grid));
    }

    #[test]
    fn unrelated_output_keeps_selection_but_overwrites_and_resize_invalidate_it() {
        let mut grid = grid();
        let position = point(px(21.), px(41.));
        let word = Selection::begin(Arc::new(grid.clone()), geometry(), position, 2).unwrap();
        assert_eq!(word.text(), "abc");
        grid.cells[15].text = 'a';
        assert!(word.matches(&grid));
        grid.cells[0].text = 'x';
        assert!(!word.matches(&grid));
        grid.cells[0].text = 'a';
        grid.columns = 5;
        assert!(!word.matches(&grid));
        assert!(Selection::begin(Arc::new(grid), geometry(), position, 2).is_none());
    }
}
