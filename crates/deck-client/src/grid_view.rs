//! Drawing a host's grid: backgrounds as quads, text as shaped runs placed
//! at their cell's column, and the cursor. Terminals and Neovim both arrive
//! as grids, so this is the only renderer either needs.

use std::sync::Arc;

use deck_protocol::{Cell, CursorShape, Grid, Rgb, Style};

use crate::cell_shapes::{self, CellEdges};
use gpui_kit::{
    App, Bounds, Font, FontStyle, FontWeight, Hsla, Pixels, SharedString, StrikethroughStyle,
    Styled, TextAlign, TextRun, UnderlineStyle, Window, fill, font, point, px, rgb, size,
};

const DEFAULT_SIZE: u8 = 12;
const FAMILY: &str = "IBM Plex Mono";
/// Built in, so code looks the same on a machine without the font. Medium is
/// the ordinary weight. The files come from google/fonts, ofl/ibmplexmono at
/// 431022a4eeb0e1009ba0126f41353d8ca2375a2a, under the SIL Open Font License
/// beside them.
const FACES: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf"),
    include_bytes!("../assets/fonts/IBMPlexMono-MediumItalic.ttf"),
    include_bytes!("../assets/fonts/IBMPlexMono-Bold.ttf"),
    include_bytes!("../assets/fonts/IBMPlexMono-BoldItalic.ttf"),
];

struct Typography {
    size: u8,
}
impl gpui_kit::Global for Typography {}

gpui_kit::actions!(deck, [Larger, Smaller, ResetType]);

pub(crate) fn register(cx: &mut App) {
    use gpui_kit::KeyBinding;
    let size = deck_protocol::paths::client_dir()
        .and_then(|folder| match std::fs::read(folder.join("font.json")) {
            Ok(bytes) => Ok(serde_json::from_slice::<u8>(&bytes)?.clamp(8, 40)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DEFAULT_SIZE),
            Err(error) => Err(error.into()),
        })
        .unwrap_or_else(|error| {
            tracing::warn!(%error,"loading font size");
            DEFAULT_SIZE
        });
    cx.set_global(Typography { size });
    if let Err(error) = cx.text_system().add_fonts(FACES.map(Into::into).to_vec()) {
        tracing::error!(%error, "loading the built-in code font");
    }
    // Code blocks and diffs take their family from the theme.
    gpui_kit::component::Theme::update(cx, |theme| theme.mono_font_family = FAMILY.into());
    cx.bind_keys([
        KeyBinding::new("ctrl-=", Larger, None),
        KeyBinding::new("ctrl-shift-=", Larger, None),
        KeyBinding::new("ctrl-+", Larger, None),
        KeyBinding::new("ctrl--", Smaller, None),
        KeyBinding::new("ctrl-0", ResetType, None),
        KeyBinding::new("tab", gpui_kit::NoAction, Some("Surface")),
        KeyBinding::new("shift-tab", gpui_kit::NoAction, Some("Surface")),
    ]);
    cx.on_action(|_: &Larger, cx| adjust(cx, 1));
    cx.on_action(|_: &Smaller, cx| adjust(cx, -1));
    cx.on_action(|_: &ResetType, cx| adjust(cx, 0));
}

fn adjust(cx: &mut App, delta: i8) {
    let size = &mut cx.global_mut::<Typography>().size;
    *size = if delta == 0 {
        DEFAULT_SIZE
    } else {
        size.saturating_add_signed(delta).clamp(8, 40)
    };
    if let Err(error) = deck_protocol::paths::client_dir().and_then(|folder| {
        deck_protocol::paths::write_atomically(
            &folder.join("font.json"),
            size.to_string().as_bytes(),
        )
    }) {
        tracing::warn!(%error,"saving font size");
    }
    cx.refresh_windows();
}

pub(crate) fn font_size(cx: &App) -> Pixels {
    px(f32::from(cx.global::<Typography>().size))
}

/// Gives code outside a grid the grid's typeface. The size stays the caller's.
pub(crate) fn code_font<T: Styled>(element: T) -> T {
    let face = styled_font(Style::empty());
    element.font_family(face.family).font_weight(face.weight)
}

/// The size of one cell in the grid's font.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CellSize {
    pub(crate) width: Pixels,
    pub(crate) height: Pixels,
}

pub(crate) fn cell_size(window: &Window, cx: &App) -> CellSize {
    let font_size = font_size(cx);
    let text_system = window.text_system();
    let font_id = text_system.resolve_font(&styled_font(Style::empty()));
    let width = text_system
        .advance(font_id, font_size, 'm')
        .map_or(font_size * 0.6, |advance| advance.width);
    CellSize {
        width,
        height: (font_size * 1.4).round(),
    }
}

/// How many whole rows and columns fit in the bounds.
pub(crate) fn fit(bounds: Bounds<Pixels>, cell: CellSize) -> (u16, u16) {
    let to_cells = |extent: f32| {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 1..=65535 first, so the cast is exact"
        )]
        let cells = extent.floor().clamp(1.0, f32::from(u16::MAX)) as u16;
        cells
    };
    (
        to_cells(bounds.size.height / cell.height),
        to_cells(bounds.size.width / cell.width),
    )
}

pub(crate) fn color(value: Rgb) -> Hsla {
    rgb(u32::from_be_bytes([0, value.red, value.green, value.blue])).into()
}

pub(crate) struct Highlights {
    pub(crate) hide_cursor: bool,
    pub(crate) selection: std::ops::Range<usize>,
    pub(crate) link: std::ops::Range<usize>,
}

pub(crate) fn paint(
    grid: Option<&Arc<Grid>>,
    bounds: Bounds<Pixels>,
    cell: CellSize,
    focused: bool,
    highlights: &Highlights,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(grid) = grid else {
        window.paint_quad(fill(bounds, color(Rgb::new(0x1e, 0x1e, 0x1e))));
        return;
    };
    window.paint_quad(fill(bounds, color(grid.default_background)));
    for row in 0..grid.rows {
        let Some(cells) = grid.row(row) else {
            break;
        };
        let y = bounds.origin.y + cell.height * f32::from(row);
        paint_row(
            cells,
            grid.default_background,
            bounds.origin.x,
            y,
            cell,
            window,
            cx,
        );
        let start = usize::from(row) * cells.len();
        let left = highlights.link.start.saturating_sub(start);
        let right = highlights.link.end.saturating_sub(start).min(cells.len());
        if left < right {
            window.paint_quad(fill(
                Bounds::new(
                    point(
                        bounds.origin.x + cell.width * count(left),
                        y + cell.height - px(1.0),
                    ),
                    size(cell.width * count(right - left), px(1.0)),
                ),
                color(deck_protocol::palette::indexed(75)),
            ));
        }
        let selection = &highlights.selection;
        let left = selection.start.saturating_sub(start);
        let right = selection.end.saturating_sub(start).min(cells.len());
        if left < right {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + cell.width * count(left), y),
                    size(cell.width * count(right - left), cell.height),
                ),
                color(deck_protocol::palette::indexed(75)).opacity(0.38),
            ));
        }
    }
    if !highlights.hide_cursor
        && let Some(cursor) = grid.cursor
    {
        let origin = point(
            bounds.origin.x + cell.width * f32::from(cursor.column),
            bounds.origin.y + cell.height * f32::from(cursor.row),
        );
        let cursor_color = color(grid.default_foreground);
        let cursor_bounds = match cursor.shape {
            CursorShape::Block => Bounds::new(origin, size(cell.width, cell.height)),
            CursorShape::Bar => Bounds::new(origin, size(px(2.0), cell.height)),
            CursorShape::Underline => Bounds::new(
                point(origin.x, origin.y + cell.height - px(2.0)),
                size(cell.width, px(2.0)),
            ),
        };
        // A translucent block keeps the character under it readable without
        // redrawing it inverted; unfocused, the cursor is fainter still.
        let alpha = match (cursor.shape, focused) {
            (CursorShape::Block, true) => 0.5,
            (CursorShape::Block, false) => 0.2,
            (_, true) => 1.0,
            (_, false) => 0.4,
        };
        window.paint_quad(fill(cursor_bounds, cursor_color.opacity(alpha)));
    }
}

/// One row: a background quad for each stretch of non-default background,
/// then a shaped run for each stretch of identical style. Each run starts at
/// its own column, so a font whose glyphs are not exactly one cell wide
/// drifts within a run, never across the row; a wide character ends its run
/// for the same reason.
fn paint_row(
    cells: &[Cell],
    default_background: Rgb,
    x: Pixels,
    y: Pixels,
    cell: CellSize,
    window: &mut Window,
    cx: &mut App,
) {
    let mut column = 0;
    while column < cells.len() {
        let background = cells[column].background;
        let start = column;
        while column < cells.len() && cells[column].background == background {
            column += 1;
        }
        if background != default_background {
            let width = cell.width * count(column - start);
            window.paint_quad(fill(
                Bounds::new(
                    point(x + cell.width * count(start), y),
                    size(width, cell.height),
                ),
                color(background),
            ));
        }
    }

    let mut column = 0;
    while column < cells.len() {
        let first = cells[column];
        if cell_shapes::is_drawn(first.text) {
            paint_shape(first, x + cell.width * count(column), y, cell, window);
            column += 1;
            continue;
        }
        let start = column;
        let mut text = String::new();
        while column < cells.len() {
            let current = cells[column];
            if cell_shapes::is_drawn(current.text)
                || current.foreground != first.foreground
                || current.style.appearance() != first.style.appearance()
            {
                break;
            }
            column += 1;
            if current.style.contains(Style::WIDE_SPACER) {
                continue;
            }
            text.push(current.text);
            let wide = cells
                .get(column)
                .is_some_and(|next| next.style.contains(Style::WIDE_SPACER));
            if wide {
                column += 1;
                break;
            }
        }
        if text.trim().is_empty() {
            continue;
        }
        let run = TextRun {
            len: text.len(),
            font: styled_font(first.style),
            color: color(first.foreground),
            background_color: None,
            underline: first
                .style
                .contains(Style::UNDERLINE)
                .then(|| UnderlineStyle {
                    thickness: px(1.0),
                    color: None,
                    wavy: false,
                }),
            strikethrough: first
                .style
                .contains(Style::STRIKETHROUGH)
                .then(|| StrikethroughStyle {
                    thickness: px(1.0),
                    color: None,
                }),
        };
        let line =
            window
                .text_system()
                .shape_line(SharedString::from(text), font_size(cx), &[run], None);
        let origin = point(x + cell.width * count(start), y);
        if let Err(error) = line.paint(origin, cell.height, TextAlign::Left, None, window, cx) {
            tracing::warn!(%error, "could not draw a run of text");
        }
    }
}

/// A block element or box-drawing line as rectangles in the cell at `x`,
/// `y`, on whole-pixel edges so neighboring cells' rectangles meet exactly.
fn paint_shape(value: Cell, x: Pixels, y: Pixels, cell: CellSize, window: &mut Window) {
    let edge = |offset: Pixels| f32::from(offset).round();
    let edges = CellEdges {
        left: edge(x),
        top: edge(y),
        right: edge(x + cell.width),
        bottom: edge(y + cell.height),
    };
    let foreground = color(value.foreground);
    cell_shapes::for_each_piece(value.text, edges, |piece| {
        window.paint_quad(fill(
            Bounds::from_corners(
                point(px(piece.left), px(piece.top)),
                point(px(piece.right), px(piece.bottom)),
            ),
            foreground.opacity(piece.alpha),
        ));
    });
}

pub(crate) fn styled_font(style: Style) -> Font {
    let mut styled = font(FAMILY);
    styled.weight = FontWeight::MEDIUM;
    if style.contains(Style::BOLD) {
        styled.weight = FontWeight::BOLD;
    }
    if style.contains(Style::ITALIC) {
        styled.style = FontStyle::Italic;
    }
    styled
}

/// A cell count as a multiplier for pixel arithmetic.
fn count(cells: usize) -> f32 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a row is at most a few thousand cells, exact in an f32"
    )]
    let cells = cells as f32;
    cells
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_flags_do_not_split_text_runs() {
        let style = Style::BOLD.with(Style::ITALIC);
        assert_eq!(style.with(Style::WRAPPED).appearance(), style);
        assert_eq!(
            style
                .with(Style::WRAPPED)
                .with(Style::WRAP_PADDING)
                .appearance(),
            style
        );
    }
}
