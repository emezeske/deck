//! Block elements (U+2580..U+259F) and box-drawing lines (U+2500..U+257F)
//! drawn as rectangles fitted to the cell rather than as font glyphs. A
//! font's glyphs stop short of the cell, which is taller than the font
//! (`FONT_SIZE * 1.3`), so block art and rules drawn from them show gaps
//! between rows; rectangles meet their neighbors exactly.
//!
//! Double lines and diagonals are left to the font. Rounded corners are
//! drawn square.

/// A filled rectangle in pixels, and the share of the foreground color it
/// is painted with (shades are partial).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Piece {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
    pub(crate) alpha: f32,
}

/// A fully painted rectangle.
fn piece(left: f32, top: f32, right: f32, bottom: f32) -> Piece {
    Piece {
        left,
        top,
        right,
        bottom,
        alpha: 1.0,
    }
}

/// A cell's edges in whole pixels: neighboring cells share edges exactly,
/// so their rectangles neither overlap nor leave a seam.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CellEdges {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
}

impl CellEdges {
    fn width(&self) -> f32 {
        self.right - self.left
    }

    fn height(&self) -> f32 {
        self.bottom - self.top
    }

    /// The part of the cell between fractions of its width and height.
    fn part(&self, left: f32, top: f32, right: f32, bottom: f32) -> Piece {
        let x = |fraction: f32| self.left + (self.width() * fraction).round();
        let y = |fraction: f32| self.top + (self.height() * fraction).round();
        piece(x(left), y(top), x(right), y(bottom))
    }
}

/// Whether the renderer draws this character itself rather than the font.
pub(crate) fn is_drawn(character: char) -> bool {
    block(character).is_some() || line(character).is_some()
}

/// Calls `paint` with each rectangle of a character the renderer draws
/// itself; does nothing for any other. A callback, not a list, so painting
/// a grid allocates nothing per cell.
pub(crate) fn for_each_piece(character: char, cell: CellEdges, mut paint: impl FnMut(Piece)) {
    if let Some(block) = block(character) {
        paint_block(block, cell, &mut paint);
    } else if let Some(line) = line(character) {
        paint_line(line, cell, &mut paint);
    }
}

#[derive(Clone, Copy)]
enum Block {
    /// The part of the cell between these fractions: left, top, right,
    /// bottom.
    Part(f32, f32, f32, f32),
    /// The whole cell at this share of the foreground color.
    Shade(f32),
    /// These quadrants: upper left, upper right, lower left, lower right.
    Quadrants(bool, bool, bool, bool),
}

fn block(character: char) -> Option<Block> {
    let eighth = |count: u8| f32::from(count) / 8.0;
    Some(match character {
        '\u{2580}' => Block::Part(0.0, 0.0, 1.0, 0.5),
        // Lower one to seven eighths, then the full block.
        '\u{2581}'..='\u{2588}' => {
            let eighths = u8::try_from(u32::from(character) - 0x2580).ok()?;
            Block::Part(0.0, 1.0 - eighth(eighths), 1.0, 1.0)
        }
        // Left seven eighths down to one eighth.
        '\u{2589}'..='\u{258f}' => {
            let eighths = 8 - u8::try_from(u32::from(character) - 0x2588).ok()?;
            Block::Part(0.0, 0.0, eighth(eighths), 1.0)
        }
        '\u{2590}' => Block::Part(0.5, 0.0, 1.0, 1.0),
        '\u{2591}' => Block::Shade(0.25),
        '\u{2592}' => Block::Shade(0.5),
        '\u{2593}' => Block::Shade(0.75),
        '\u{2594}' => Block::Part(0.0, 0.0, 1.0, eighth(1)),
        '\u{2595}' => Block::Part(eighth(7), 0.0, 1.0, 1.0),
        '\u{2596}' => Block::Quadrants(false, false, true, false),
        '\u{2597}' => Block::Quadrants(false, false, false, true),
        '\u{2598}' => Block::Quadrants(true, false, false, false),
        '\u{2599}' => Block::Quadrants(true, false, true, true),
        '\u{259a}' => Block::Quadrants(true, false, false, true),
        '\u{259b}' => Block::Quadrants(true, true, true, false),
        '\u{259c}' => Block::Quadrants(true, true, false, true),
        '\u{259d}' => Block::Quadrants(false, true, false, false),
        '\u{259e}' => Block::Quadrants(false, true, true, false),
        '\u{259f}' => Block::Quadrants(false, true, true, true),
        _ => return None,
    })
}

fn paint_block(block: Block, cell: CellEdges, paint: &mut impl FnMut(Piece)) {
    match block {
        Block::Part(left, top, right, bottom) => paint(cell.part(left, top, right, bottom)),
        Block::Shade(alpha) => paint(Piece {
            alpha,
            ..cell.part(0.0, 0.0, 1.0, 1.0)
        }),
        Block::Quadrants(upper_left, upper_right, lower_left, lower_right) => {
            for (shown, left, top) in [
                (upper_left, 0.0, 0.0),
                (upper_right, 0.5, 0.0),
                (lower_left, 0.0, 0.5),
                (lower_right, 0.5, 0.5),
            ] {
                if shown {
                    paint(cell.part(left, top, left + 0.5, top + 0.5));
                }
            }
        }
    }
}

/// How heavy a line's arm is: 0 none, 1 light, 2 heavy.
type Weight = u8;

#[derive(Clone, Copy)]
enum Line {
    /// Arms from the center to the left, right, top and bottom edges.
    Arms {
        left: Weight,
        right: Weight,
        up: Weight,
        down: Weight,
    },
    /// A dashed line across the cell, with this many dashes.
    Dashed {
        horizontal: bool,
        weight: Weight,
        dashes: u8,
    },
}

/// The arms of U+2500..U+254B, in order, as left, right, up and down
/// weights, with `-` for the dashed lines (U+2504..U+250B) handled apart.
const ARMS_2500: [&str; 76] = [
    "1100", "2200", "0011", "0022", "-", "-", "-", "-", "-", "-", "-", "-", "0101", "0201", "0102",
    "0202", "1001", "2001", "1002", "2002", "0110", "0210", "0120", "0220", "1010", "2010", "1020",
    "2020", "0111", "0211", "0121", "0112", "0122", "0221", "0212", "0222", "1011", "2011", "1021",
    "1012", "1022", "2021", "2012", "2022", "1101", "2101", "1201", "2201", "1102", "2102", "1202",
    "2202", "1110", "2110", "1210", "2210", "1120", "2120", "1220", "2220", "1111", "2111", "1211",
    "2211", "1121", "1112", "1122", "2121", "1221", "2112", "1212", "2221", "2212", "2122", "1222",
    "2222",
];

/// U+256D..U+2570 (rounded corners, drawn square), then U+2574..U+257F (half
/// lines and mixed weights).
const ARMS_256D: [&str; 4] = ["0101", "1001", "1010", "0110"];
const ARMS_2574: [&str; 12] = [
    "1000", "0010", "0100", "0001", "2000", "0020", "0200", "0002", "1200", "0012", "2100", "0021",
];

fn arms(code: &str) -> Option<Line> {
    let mut weights = code.bytes().map(|digit| digit.checked_sub(b'0'));
    Some(Line::Arms {
        left: weights.next()??,
        right: weights.next()??,
        up: weights.next()??,
        down: weights.next()??,
    })
}

fn line(character: char) -> Option<Line> {
    let code = u32::from(character);
    let index = |first: u32| usize::try_from(code - first).ok();
    let dashed = |horizontal, weight, dashes| {
        Some(Line::Dashed {
            horizontal,
            weight,
            dashes,
        })
    };
    match code {
        0x2504 => dashed(true, 1, 3),
        0x2505 => dashed(true, 2, 3),
        0x2506 => dashed(false, 1, 3),
        0x2507 => dashed(false, 2, 3),
        0x2508 => dashed(true, 1, 4),
        0x2509 => dashed(true, 2, 4),
        0x250a => dashed(false, 1, 4),
        0x250b => dashed(false, 2, 4),
        0x254c => dashed(true, 1, 2),
        0x254d => dashed(true, 2, 2),
        0x254e => dashed(false, 1, 2),
        0x254f => dashed(false, 2, 2),
        0x2500..=0x254b => arms(ARMS_2500.get(index(0x2500)?)?),
        0x256d..=0x2570 => arms(ARMS_256D.get(index(0x256d)?)?),
        0x2574..=0x257f => arms(ARMS_2574.get(index(0x2574)?)?),
        _ => None,
    }
}

/// A line's thickness in pixels: light lines are one pixel at the default
/// font size and grow with the cell, heavy ones are twice that.
fn thickness(cell: CellEdges, weight: Weight) -> f32 {
    let light = (cell.height() / 18.0).round().max(1.0);
    light * f32::from(weight)
}

/// Where a line of this thickness starts across a span, centered and on a
/// whole pixel.
fn centered(start: f32, span: f32, thickness: f32) -> f32 {
    start + ((span - thickness) / 2.0).floor()
}

fn paint_line(line: Line, cell: CellEdges, paint: &mut impl FnMut(Piece)) {
    match line {
        Line::Arms {
            left,
            right,
            up,
            down,
        } => {
            // Every arm reaches across the center square, as wide as the
            // heaviest arm, so arms of different weights join without a
            // notch, and a lone half line ends at the center.
            let heaviest = thickness(cell, left.max(right).max(up).max(down));
            let center_left = centered(cell.left, cell.width(), heaviest);
            let center_top = centered(cell.top, cell.height(), heaviest);
            let horizontal = |weight: Weight, from: f32, to: f32| {
                let thick = thickness(cell, weight);
                let top = centered(cell.top, cell.height(), thick);
                piece(from, top, to, top + thick)
            };
            let vertical = |weight: Weight, from: f32, to: f32| {
                let thick = thickness(cell, weight);
                let left = centered(cell.left, cell.width(), thick);
                piece(left, from, left + thick, to)
            };
            if left > 0 {
                paint(horizontal(left, cell.left, center_left + heaviest));
            }
            if right > 0 {
                paint(horizontal(right, center_left, cell.right));
            }
            if up > 0 {
                paint(vertical(up, cell.top, center_top + heaviest));
            }
            if down > 0 {
                paint(vertical(down, center_top, cell.bottom));
            }
        }
        Line::Dashed {
            horizontal,
            weight,
            dashes,
        } => {
            let thick = thickness(cell, weight);
            let share = 1.0 / f32::from(dashes);
            for dash in 0..dashes {
                // Each dash fills the first half of its share of the cell,
                // so the dashing stays even across neighboring cells.
                let from = f32::from(dash) * share;
                let to = from + share / 2.0;
                paint(if horizontal {
                    let top = centered(cell.top, cell.height(), thick);
                    Piece {
                        top,
                        bottom: top + thick,
                        ..cell.part(from, 0.0, to, 1.0)
                    }
                } else {
                    let left = centered(cell.left, cell.width(), thick);
                    Piece {
                        left,
                        right: left + thick,
                        ..cell.part(0.0, from, 1.0, to)
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: CellEdges = CellEdges {
        left: 10.0,
        top: 20.0,
        right: 18.0,
        bottom: 38.0,
    };

    fn pieces(character: char) -> Vec<Piece> {
        let mut pieces = Vec::new();
        for_each_piece(character, CELL, |piece| pieces.push(piece));
        pieces
    }

    #[test]
    fn blocks_fill_their_share_of_the_whole_cell() {
        assert_eq!(pieces('\u{2588}'), vec![piece(10.0, 20.0, 18.0, 38.0)]);
        assert_eq!(pieces('\u{2580}'), vec![piece(10.0, 20.0, 18.0, 29.0)]);
        // Lower one eighth of 18 px rounds to 2 px.
        assert_eq!(pieces('\u{2581}'), vec![piece(10.0, 36.0, 18.0, 38.0)]);
        assert_eq!(pieces('\u{258f}'), vec![piece(10.0, 20.0, 11.0, 38.0)]);
        assert_eq!(
            pieces('\u{259a}'),
            vec![piece(10.0, 20.0, 14.0, 29.0), piece(14.0, 29.0, 18.0, 38.0)]
        );
        assert_eq!(
            pieces('\u{2592}'),
            vec![Piece {
                alpha: 0.5,
                ..piece(10.0, 20.0, 18.0, 38.0)
            }]
        );
    }

    #[test]
    fn lines_reach_the_edges_and_join_at_the_center() {
        // Light horizontal: full width, one pixel, centered in 18 px.
        assert_eq!(
            pieces('\u{2500}'),
            vec![piece(10.0, 28.0, 14.0, 29.0), piece(13.0, 28.0, 18.0, 29.0)]
        );
        // A cross reaches all four edges through the one-pixel center.
        assert_eq!(
            pieces('\u{253c}'),
            vec![
                piece(10.0, 28.0, 14.0, 29.0),
                piece(13.0, 28.0, 18.0, 29.0),
                piece(13.0, 20.0, 14.0, 29.0),
                piece(13.0, 28.0, 14.0, 38.0),
            ]
        );
        // Heavy is two pixels, centered.
        assert_eq!(
            pieces('\u{2501}'),
            vec![piece(10.0, 28.0, 15.0, 30.0), piece(13.0, 28.0, 18.0, 30.0)]
        );
        // A lone half line stops at the center.
        assert_eq!(pieces('\u{2574}'), vec![piece(10.0, 28.0, 14.0, 29.0)]);
    }

    #[test]
    fn the_arm_table_matches_known_characters() {
        let arms_of = |character| match line(character) {
            Some(Line::Arms {
                left,
                right,
                up,
                down,
            }) => Some([left, right, up, down]),
            _ => None,
        };
        assert_eq!(arms_of('\u{250c}'), Some([0, 1, 0, 1])); // light down and right
        assert_eq!(arms_of('\u{2533}'), Some([2, 2, 0, 2])); // heavy down and horizontal
        assert_eq!(arms_of('\u{254b}'), Some([2, 2, 2, 2])); // heavy cross
        assert_eq!(arms_of('\u{2570}'), Some([0, 1, 1, 0])); // rounded up and right
        assert_eq!(arms_of('\u{257f}'), Some([0, 0, 2, 1])); // heavy up, light down
    }

    #[test]
    fn dashed_lines_leave_gaps() {
        let dashes = pieces('\u{2504}');
        assert_eq!(dashes.len(), 3);
        assert!(dashes.windows(2).all(|pair| pair[0].right < pair[1].left));
    }

    #[test]
    fn the_font_draws_everything_else() {
        for character in ['a', ' ', '\u{2550}', '\u{2571}', '\u{25a0}', '\u{257f}'] {
            assert_eq!(
                is_drawn(character),
                character == '\u{257f}',
                "{character:?}"
            );
        }
    }
}
