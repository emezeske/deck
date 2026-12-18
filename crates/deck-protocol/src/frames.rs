//! A surface's screen in few bytes. Cells travel as runs of identical cells
//! (a terminal row is mostly one blank cell repeated), and after a client
//! has one full `Frame` of a surface, the host sends only an `Update`: how
//! far the screen scrolled, the rows that differ after that, and the cursor.
//!
//! An update applies to the last frame the host sent that client, and TCP
//! delivers frames in order or not at all, so no acknowledgement is needed:
//! a client that ever finds an update it cannot apply (a gap in the
//! sequence numbers, a size that does not match) asks for a full frame
//! again rather than draw a wrong screen.

use serde::{Deserialize, Serialize};

use crate::{Cell, Cursor, Grid, Rgb};

/// The most cells a decoded screen may have: a host clamps a surface to
/// 1000 by 1000. A run count is 16 bits, so a small message could
/// otherwise claim billions of cells.
pub const MAX_CELLS: usize = 1000 * 1000;

/// `count` copies of `cell`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub count: u16,
    pub cell: Cell,
}

/// The cells as runs of identical neighbors.
#[must_use]
pub fn encode_runs(cells: &[Cell]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for cell in cells {
        match runs.last_mut() {
            Some(run) if run.cell == *cell && run.count < u16::MAX => run.count += 1,
            _ => runs.push(Run {
                count: 1,
                cell: *cell,
            }),
        }
    }
    runs
}

/// The cells of `runs`, if they come to exactly `expected` cells.
#[must_use]
pub fn decode_runs(runs: &[Run], expected: usize) -> Option<Vec<Cell>> {
    if expected > MAX_CELLS || !runs_fill(runs, expected) {
        return None;
    }
    let mut cells = Vec::with_capacity(expected);
    for run in runs {
        cells.extend(std::iter::repeat_n(run.cell, usize::from(run.count)));
    }
    Some(cells)
}

/// Whether `runs` come to exactly `expected` cells, none of them empty.
/// Checked before anything is allocated or written, so a run count from
/// the other side never sizes a buffer.
fn runs_fill(runs: &[Run], expected: usize) -> bool {
    let mut total = 0_usize;
    for run in runs {
        let count = usize::from(run.count);
        if count == 0 || count > expected - total {
            return false;
        }
        total += count;
    }
    total == expected
}

/// A whole screen, with its cells as runs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Frame {
    pub editor_path: Option<String>,
    pub links: Vec<crate::Hyperlink>,
    pub rows: u16,
    pub columns: u16,
    pub runs: Vec<Run>,
    pub cursor: Option<Cursor>,
    pub viewport: Option<crate::Viewport>,
    pub default_foreground: Rgb,
    pub default_background: Rgb,
}

impl Frame {
    #[must_use]
    pub fn of(grid: &Grid) -> Self {
        Self {
            rows: grid.rows,
            columns: grid.columns,
            runs: encode_runs(&grid.cells),
            cursor: grid.cursor,
            viewport: grid.viewport,
            editor_path: grid.editor_path.clone(),
            links: grid.links.clone(),
            default_foreground: grid.default_foreground,
            default_background: grid.default_background,
        }
    }

    /// The screen, or `None` for an empty frame or runs that do not fill it.
    #[must_use]
    pub fn to_grid(&self) -> Option<Grid> {
        if self.rows == 0 || self.columns == 0 {
            return None;
        }
        let cells = decode_runs(
            &self.runs,
            usize::from(self.rows) * usize::from(self.columns),
        )?;
        Some(Grid {
            rows: self.rows,
            columns: self.columns,
            cells,
            cursor: self.cursor,
            viewport: self.viewport,
            editor_path: self.editor_path.clone(),
            links: self.links.clone(),
            default_foreground: self.default_foreground,
            default_background: self.default_background,
        })
    }
}

/// One row's new cells.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RowUpdate {
    pub row: u16,
    pub runs: Vec<Run>,
}

/// What changed since the last frame: the screen first moves up by
/// `scroll` rows (the top rows leave, blank rows in the default colors
/// enter at the bottom), then `rows` replace whole rows, and the cursor is
/// `cursor`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Update {
    pub links: Option<Vec<crate::Hyperlink>>,
    pub scroll: u16,
    pub rows: Vec<RowUpdate>,
    pub cursor: Option<Cursor>,
    pub viewport: Option<crate::Viewport>,
}

/// What turns `old` into `new`, or `None` when they differ in size or
/// default colors, which a full frame carries instead.
#[must_use]
pub fn diff(old: &Grid, new: &Grid) -> Option<Update> {
    if old.rows != new.rows
        || old.columns != new.columns
        || old.editor_path != new.editor_path
        || old.default_foreground != new.default_foreground
        || old.default_background != new.default_background
        || new.cells.len() != usize::from(new.rows) * usize::from(new.columns)
        || old.cells.len() != new.cells.len()
    {
        return None;
    }
    let blank = blank_cell(new);
    let scroll = best_scroll(old, new, blank);
    // Row `row` of `new` against what `old` scrolled up holds there: a row
    // of `old`, or a blank row entering at the bottom.
    let differs = |row: usize| -> bool {
        let source = row + usize::from(scroll);
        if source < usize::from(old.rows) {
            row_cells(old, source) != row_cells(new, row)
        } else {
            row_cells(new, row).iter().any(|cell| *cell != blank)
        }
    };
    let rows = (0..usize::from(new.rows))
        .filter(|&row| differs(row))
        .filter_map(|row| {
            Some(RowUpdate {
                row: u16::try_from(row).ok()?,
                runs: encode_runs(row_cells(new, row)),
            })
        })
        .collect();
    Some(Update {
        scroll,
        rows,
        cursor: new.cursor,
        viewport: new.viewport,
        links: (old.links != new.links).then(|| new.links.clone()),
    })
}

/// The shift that lines the most rows of `old` up with `new`, so output
/// scrolling up sends only its new rows, also above rows that stay put (an
/// agent's input box, a status line), which an exact match of the whole
/// screen would miss. Rows are compared by hash, so the choice costs
/// O(rows^2), not O(rows^2 * columns); the rows sent are then found by
/// comparing cells, so a collision costs bytes, never a wrong screen. Ties
/// go to the smaller shift, none at all first.
fn best_scroll(old: &Grid, new: &Grid, blank: Cell) -> u16 {
    let rows = usize::from(new.rows);
    let old_hashes: Vec<u64> = (0..rows).map(|row| row_hash(row_cells(old, row))).collect();
    let new_hashes: Vec<u64> = (0..rows).map(|row| row_hash(row_cells(new, row))).collect();
    let blank_hash = row_hash(&vec![blank; usize::from(new.columns)]);
    let cost = |scroll: usize| -> usize {
        let kept = new_hashes
            .iter()
            .zip(&old_hashes[scroll..])
            .filter(|(new_hash, old_hash)| new_hash != old_hash)
            .count();
        let entering = new_hashes[rows - scroll..]
            .iter()
            .filter(|hash| **hash != blank_hash)
            .count();
        kept + entering
    };
    let mut best = (0, cost(0));
    for scroll in 1..rows {
        let scroll_cost = cost(scroll);
        if scroll_cost < best.1 {
            best = (scroll, scroll_cost);
        }
    }
    u16::try_from(best.0).unwrap_or(0)
}

/// The cells of a row of a grid whose cells fill it (`diff` checks).
fn row_cells(grid: &Grid, row: usize) -> &[Cell] {
    let columns = usize::from(grid.columns);
    grid.cells
        .get(row * columns..(row + 1) * columns)
        .unwrap_or(&[])
}

/// A fast, non-cryptographic hash of a row, mixing each cell's bits in by
/// rotate, xor and multiply. Only `best_scroll` uses it, where a collision
/// costs bytes, not correctness. The standard library's `DefaultHasher`
/// (`SipHash`) made a diff about 9 times slower.
fn row_hash(cells: &[Cell]) -> u64 {
    const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
    let color =
        |rgb: Rgb| u64::from(rgb.red) << 16 | u64::from(rgb.green) << 8 | u64::from(rgb.blue);
    let mut hash = 0_u64;
    for cell in cells {
        let text_style_foreground = u64::from(u32::from(cell.text))
            | u64::from(cell.style.0) << 24
            | color(cell.foreground) << 32;
        for word in [text_style_foreground, color(cell.background)] {
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(MULTIPLIER);
        }
    }
    hash
}

/// The cell a scroll brings in at the bottom.
fn blank_cell(grid: &Grid) -> Cell {
    Cell {
        text: ' ',
        foreground: grid.default_foreground,
        background: grid.default_background,
        style: crate::Style::empty(),
    }
}

/// Moves the screen up by `rows`, blank default rows entering at the bottom.
fn scroll_up(grid: &mut Grid, rows: u16) {
    let columns = usize::from(grid.columns);
    let shift = usize::from(rows.min(grid.rows)) * columns;
    grid.cells.drain(..shift.min(grid.cells.len()));
    let blank = blank_cell(grid);
    grid.cells.resize(usize::from(grid.rows) * columns, blank);
}

/// Applies `update` to `grid`, the screen it was made from. Fails, leaving
/// `grid` as it was, for an update that does not fit it.
///
/// The update comes from the other side, so everything is checked before
/// the first cell changes, and nothing in it sizes an allocation or the
/// work done: the rows must ascend, as `diff` makes them, so an update
/// writes at most each row once however many entries it claims.
pub fn apply(grid: &mut Grid, update: &Update) -> Result<(), String> {
    if grid.cells.len() != usize::from(grid.rows) * usize::from(grid.columns) {
        return Err("the screen's cells do not fill it".to_owned());
    }
    if update.scroll >= grid.rows.max(1) && update.scroll != 0 {
        return Err(format!(
            "a scroll of {} rows on a screen of {}",
            update.scroll, grid.rows
        ));
    }
    let columns = usize::from(grid.columns);
    let mut previous: Option<u16> = None;
    for row_update in &update.rows {
        if row_update.row >= grid.rows {
            return Err(format!("row {} past the last", row_update.row));
        }
        if previous.is_some_and(|previous| row_update.row <= previous) {
            return Err(format!("row {} out of order", row_update.row));
        }
        previous = Some(row_update.row);
        if !runs_fill(&row_update.runs, columns) {
            return Err(format!("row {} is not one row long", row_update.row));
        }
    }
    scroll_up(grid, update.scroll);
    for row_update in &update.rows {
        let start = usize::from(row_update.row) * columns;
        let mut targets = grid.cells[start..start + columns].iter_mut();
        for run in &row_update.runs {
            for target in targets.by_ref().take(usize::from(run.count)) {
                *target = run.cell;
            }
        }
    }
    grid.cursor = update.cursor;
    grid.viewport = update.viewport;
    if let Some(links) = &update.links {
        grid.links.clone_from(links);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CursorShape, Style};

    const FOREGROUND: Rgb = Rgb::new(200, 200, 200);
    const BACKGROUND: Rgb = Rgb::new(20, 20, 20);

    fn cell(text: char) -> Cell {
        Cell {
            text,
            foreground: FOREGROUND,
            background: BACKGROUND,
            style: Style::empty(),
        }
    }

    fn grid_of(lines: &[&str], columns: u16) -> Grid {
        let rows = u16::try_from(lines.len()).unwrap();
        let mut grid = Grid::blank(rows, columns, FOREGROUND, BACKGROUND);
        for (row, line) in lines.iter().enumerate() {
            for (column, text) in line.chars().enumerate() {
                grid.cells[row * usize::from(columns) + column] = cell(text);
            }
        }
        grid
    }

    /// A small deterministic generator (xorshift64).
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    #[test]
    fn runs_round_trip_and_a_blank_row_is_one_run() {
        let grid = grid_of(&["yes", ""], 80);
        let runs = encode_runs(grid.row(1).unwrap());
        assert_eq!(runs.len(), 1);
        assert_eq!(
            decode_runs(&encode_runs(&grid.cells), 160),
            Some(grid.cells)
        );
    }

    #[test]
    fn runs_that_do_not_come_to_the_size_are_refused() {
        let runs = vec![Run {
            count: 3,
            cell: cell('x'),
        }];
        assert_eq!(decode_runs(&runs, 2), None);
        assert_eq!(decode_runs(&runs, 4), None);
        let zero = vec![Run {
            count: 0,
            cell: cell('x'),
        }];
        assert_eq!(decode_runs(&zero, 0), None);
        // Many full runs claim far more than any screen holds.
        let huge = vec![
            Run {
                count: u16::MAX,
                cell: cell('x'),
            };
            100
        ];
        assert_eq!(decode_runs(&huge, MAX_CELLS + 1), None);
    }

    #[test]
    fn a_frame_must_have_a_row_and_a_column() {
        for (rows, columns) in [(0, 0), (0, 3), (3, 0)] {
            let grid = Grid::blank(rows, columns, FOREGROUND, BACKGROUND);
            assert!(Frame::of(&grid).to_grid().is_none());
        }
    }

    #[test]
    fn a_frame_round_trips_and_a_short_one_is_refused() {
        let mut grid = grid_of(&["hello", "world"], 10);
        grid.cursor = Some(Cursor {
            row: 1,
            column: 5,
            shape: CursorShape::Block,
        });
        assert_eq!(Frame::of(&grid).to_grid(), Some(grid.clone()));
        let mut short = Frame::of(&grid);
        short.rows = 3;
        assert_eq!(short.to_grid(), None);
    }

    #[test]
    fn output_scrolling_up_sends_only_the_new_rows() {
        let old = grid_of(&["one", "two", "three", "four"], 20);
        let new = grid_of(&["two", "three", "four", "five"], 20);
        let update = diff(&old, &new).unwrap();
        assert_eq!(update.scroll, 1);
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].row, 3);
        let mut applied = old;
        apply(&mut applied, &update).unwrap();
        assert_eq!(applied, new);
    }

    #[test]
    fn output_scrolling_above_a_fixed_input_box_sends_only_the_new_rows() {
        let old = grid_of(&["one", "two", "three", "four", "> typed"], 20);
        let new = grid_of(&["two", "three", "four", "five", "> typed"], 20);
        let update = diff(&old, &new).unwrap();
        assert_eq!(update.scroll, 1);
        let rows: Vec<u16> = update.rows.iter().map(|row| row.row).collect();
        assert_eq!(rows, vec![3, 4]);
        let mut applied = old;
        apply(&mut applied, &update).unwrap();
        assert_eq!(applied, new);
    }

    #[test]
    fn an_update_naming_a_row_twice_or_out_of_order_is_refused() {
        let mut grid = grid_of(&["a", "b"], 4);
        let before = grid.clone();
        let row = |row| RowUpdate {
            row,
            runs: encode_runs(&[cell('x'); 4]),
        };
        // Many entries for one row would let a small message cost a large
        // amount of work and memory on a wide screen.
        for rows in [vec![row(0), row(0)], vec![row(1), row(0)]] {
            let update = Update {
                links: None,
                scroll: 0,
                rows,
                cursor: None,
                viewport: None,
            };
            assert!(apply(&mut grid, &update).is_err());
        }
        assert_eq!(grid, before);
    }

    #[test]
    fn a_keystroke_sends_one_row() {
        let old = grid_of(&["$ ", "", ""], 40);
        let new = grid_of(&["$ l", "", ""], 40);
        let update = diff(&old, &new).unwrap();
        assert_eq!((update.scroll, update.rows.len()), (0, 1));
    }

    #[test]
    fn a_change_of_size_or_colors_needs_a_full_frame() {
        let old = grid_of(&["a"], 10);
        assert_eq!(diff(&old, &grid_of(&["a"], 11)), None);
        let mut recolored = old.clone();
        recolored.default_background = Rgb::new(0, 0, 0);
        assert_eq!(diff(&old, &recolored), None);
    }

    #[test]
    fn an_update_that_does_not_fit_is_refused_and_changes_nothing() {
        let mut grid = grid_of(&["a", "b"], 4);
        let before = grid.clone();
        let past_end = Update {
            links: None,
            scroll: 0,
            rows: vec![RowUpdate {
                row: 2,
                runs: encode_runs(&[cell('x'); 4]),
            }],
            cursor: None,
            viewport: None,
        };
        assert!(apply(&mut grid, &past_end).is_err());
        let too_long = Update {
            links: None,
            scroll: 0,
            rows: vec![RowUpdate {
                row: 0,
                runs: encode_runs(&[cell('x'); 5]),
            }],
            cursor: None,
            viewport: None,
        };
        assert!(apply(&mut grid, &too_long).is_err());
        let scrolled_away = Update {
            links: None,
            scroll: 2,
            rows: Vec::new(),
            cursor: None,
            viewport: None,
        };
        assert!(apply(&mut grid, &scrolled_away).is_err());
        assert_eq!(grid, before);
    }

    #[test]
    fn applying_the_diff_of_random_edits_gives_the_new_screen() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let letters: Vec<char> = "abcdefghij ".chars().collect();
        for _ in 0..2_000 {
            let rows = u16::try_from(1 + random.below(12)).unwrap();
            let columns = u16::try_from(1 + random.below(20)).unwrap();
            let mut old = Grid::blank(rows, columns, FOREGROUND, BACKGROUND);
            for cell_value in &mut old.cells {
                *cell_value = cell(letters[usize::try_from(random.below(11)).unwrap()]);
            }
            let mut new = old.clone();
            if rows > 1 && random.below(2) == 0 {
                scroll_up(
                    &mut new,
                    u16::try_from(1 + random.below(u64::from(rows - 1))).unwrap(),
                );
            }
            for _ in 0..random.below(6) {
                let index = usize::try_from(random.below(new.cells.len() as u64)).unwrap();
                new.cells[index] = cell(letters[usize::try_from(random.below(11)).unwrap()]);
            }
            if random.below(3) == 0 {
                new.cursor = Some(Cursor {
                    row: u16::try_from(random.below(u64::from(rows))).unwrap(),
                    column: 0,
                    shape: CursorShape::Bar,
                });
            }
            let update = diff(&old, &new).unwrap();
            let mut applied = old.clone();
            apply(&mut applied, &update).unwrap();
            assert_eq!(applied, new);
        }
    }
}
