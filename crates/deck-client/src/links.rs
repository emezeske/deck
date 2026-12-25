//! Hit testing uses grid positions, including soft wraps and wide glyphs.
use deck_protocol::{Grid, Style, files::Kind};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Url(String),
    Path {
        path: String,
        line: u32,
        column: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) range: Range<usize>,
    pub(crate) target: Target,
}

fn suffix(value: &str) -> Option<(&str, u32)> {
    let (base, number) = value.rsplit_once(':')?;
    Some((base, number.parse().ok()?))
}

fn file_uri_path(path: &str) -> Option<String> {
    // A drive in a file URI has a leading slash, even on a Unix viewer.
    let path = match path.as_bytes() {
        [b'/', drive, b':', b'/', ..] if drive.is_ascii_alphabetic() => &path[1..],
        _ => path,
    };
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

fn parse(value: &str) -> Option<Target> {
    parse_link(value, false)
}

pub(crate) fn is_markdown(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
    })
}

pub(crate) fn markdown(value: &str) -> Option<Target> {
    parse_link(value, true)
}

fn parse_link(value: &str, markdown: bool) -> Option<Target> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    if let Some((scheme, rest)) = value.split_once("://") {
        if matches!(scheme, "http" | "https")
            && !rest.is_empty()
            && !rest.contains(char::is_whitespace)
        {
            return Some(Target::Url(value.into()));
        }
        if scheme != "file" || !rest.starts_with('/') {
            return None;
        }
    }
    let uri = value.strip_prefix("file://");
    let value = uri.unwrap_or(value);
    let (value, fragment) = if markdown {
        value
            .split_once('#')
            .map_or((value, None), |(path, fragment)| {
                (
                    path,
                    fragment
                        .strip_prefix('L')
                        .and_then(|n| n.parse::<u32>().ok()),
                )
            })
    } else {
        (value, None)
    };
    let (path, line, column) = match suffix(value) {
        Some((base, n)) => suffix(base).map_or((base, n, 1), |(file, row)| (file, row, n)),
        None => (value, fragment.unwrap_or(1), 1),
    };
    let path = if uri.is_some() || markdown {
        file_uri_path(path)?
    } else {
        path.to_owned()
    };
    if !path.contains(['/', '\\'])
        && Kind::of(&path) == Kind::Other
        && !is_markdown(&path)
        && !matches!(
            path.as_str(),
            "Makefile" | "Dockerfile" | "README" | "LICENSE"
        )
    {
        return None;
    }
    if path.len() < 2
        || path.chars().any(char::is_control)
        || matches!(path.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
        || path
            .chars()
            .all(|c| c.is_ascii_digit() || "./\\".contains(c))
    {
        return None;
    }
    Some(Target::Path { path, line, column })
}

/// A Markdown link, with a relative path joined to its document's directory.
pub(crate) fn resolve(url: &str, directory: &str) -> Option<Target> {
    let mut target = markdown(url)?;
    if let Target::Path { path, .. } = &mut target {
        if path.contains(':')
            && !matches!(path.as_bytes(),[drive,b':',b'/'|b'\\',..] if drive.is_ascii_alphabetic())
        {
            return None;
        }
        if !path.starts_with('/') && !path.contains(':') {
            if directory.is_empty() || path.starts_with('\\') {
                return None;
            }
            let separator = if directory.contains('\\') { '\\' } else { '/' };
            *path = format!(
                "{}{separator}{path}",
                directory.trim_end_matches(['/', '\\'])
            );
        }
    }
    Some(target)
}

/// The machine a linked path belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    Session,
    Viewer,
    Elsewhere,
}

/// An agent can link to a file it copied to the viewer's machine. A drive
/// path cannot name a file on a Unix host, nor `/Users/...` one on Windows,
/// so such a path is the viewer's when it fits the viewer's platform.
/// `directory` is the session's and tells its platform.
pub(crate) fn owner(path: &str, directory: &str, viewer_windows: bool) -> Owner {
    let drive =
        matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
    let unix = path.starts_with('/');
    let foreign = if directory.starts_with('/') {
        drive
    } else {
        !directory.is_empty() && unix
    };
    if !foreign {
        Owner::Session
    } else if drive == viewer_windows {
        Owner::Viewer
    } else {
        Owner::Elsewhere
    }
}

pub(crate) fn at(grid: &Grid, row: u16, column: u16) -> Option<Link> {
    if row >= grid.rows || column >= grid.columns {
        return None;
    }
    let columns = usize::from(grid.columns);
    let index = usize::from(row) * columns + usize::from(column);
    let cell = grid.cells.get(index)?;
    if cell.foreground == cell.background {
        return None;
    }
    if let Some(link) = grid
        .links
        .iter()
        .find(|link| link.cells.contains(&index) && link.cells.end <= grid.cells.len())
    {
        return Some(Link {
            range: link.cells.clone(),
            target: parse(&link.uri)?,
        });
    }
    let mut start = index - index % columns;
    let mut end = start + columns;
    while start > 0
        && index - start < 4096
        && grid.cells.get(start - 1)?.style.contains(Style::WRAPPED)
    {
        start -= columns;
    }
    while end < grid.cells.len()
        && end - index < 4096
        && grid.cells.get(end - 1)?.style.contains(Style::WRAPPED)
    {
        end += columns;
    }
    let cells = grid.cells.get(start..end)?;
    let offset = index - start;
    let padding = |cell: &deck_protocol::Cell| {
        cell.style.contains(Style::WIDE_SPACER) || cell.style.contains(Style::WRAP_PADDING)
    };
    let concealed =
        |cell: &deck_protocol::Cell| cell.foreground == cell.background && !padding(cell);
    let separator = |cell: &deck_protocol::Cell| {
        !padding(cell)
            && (concealed(cell)
                || cell.text.is_whitespace()
                || "<>\"'\x60()[]{}|".contains(cell.text))
    };
    let mut left = cells[..offset]
        .iter()
        .rposition(separator)
        .map_or(0, |i| i + 1);
    let mut right = cells[offset..]
        .iter()
        .position(separator)
        .map_or(cells.len(), |i| i + offset);
    if let Some(open) = cells[..offset]
        .iter()
        .rposition(|cell| "\"'\x60".contains(cell.text))
        && let Some(close) = cells[offset..]
            .iter()
            .position(|cell| cell.text == cells[open].text)
        && !cells[open + 1..offset + close]
            .iter()
            .any(|cell| concealed(cell) || cell.text == '\t')
    {
        left = open + 1;
        right = offset + close;
    }
    while right > left && ".,;:!?".contains(cells[right - 1].text) {
        right -= 1;
    }
    if !(left..right).contains(&offset) {
        return None;
    }
    let text: String = cells[left..right]
        .iter()
        .filter(|cell| !padding(cell))
        .map(|cell| cell.text)
        .collect();
    Some(Link {
        range: start + left..start + right,
        target: parse(&text)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_the_session_machine_cannot_have_belongs_to_a_viewer_that_can() {
        let (mac, windows) = ("/Users/me/work", r"C:\work");
        for (path, directory, viewer_windows, expected) in [
            ("C:/Users/me/a.html", mac, true, Owner::Viewer),
            (r"C:\Users\me\a.html", mac, true, Owner::Viewer),
            ("C:/Users/me/a.html", mac, false, Owner::Elsewhere),
            ("/Users/me/a.html", mac, true, Owner::Session),
            ("C:/Users/me/a.html", windows, true, Owner::Session),
            ("C:/Users/me/a.html", windows, false, Owner::Session),
            ("/Users/me/a.html", windows, false, Owner::Viewer),
            ("/Users/me/a.html", windows, true, Owner::Elsewhere),
            ("docs/a.html", mac, true, Owner::Session),
            ("C:/Users/me/a.html", "", true, Owner::Session),
        ] {
            assert_eq!(
                owner(path, directory, viewer_windows),
                expected,
                "{path} in {directory}"
            );
        }
    }

    #[test]
    fn file_uris_decode_on_any_viewer_without_rewriting_literal_paths() {
        for bad in ["file:///a/%00x", "file:///a/%FF", "file:///%2Fserver/a"] {
            assert_eq!(parse(bad), None);
        }
        for (input, expected) in [
            ("file:///C:/My%20Project/x.rs", "C:/My Project/x.rs"),
            ("file:///tmp/%C3%A9%23x.txt", "/tmp/é#x.txt"),
            ("src/a%20b.rs", "src/a%20b.rs"),
        ] {
            assert_eq!(
                parse(input),
                Some(Target::Path {
                    path: expected.into(),
                    line: 1,
                    column: 1,
                })
            );
        }
    }

    #[test]
    fn hidden_cells_separate_visible_links() {
        let mut grid = Grid::blank(
            1,
            30,
            deck_protocol::palette::FOREGROUND,
            deck_protocol::palette::BACKGROUND,
        );
        for (cell, c) in grid
            .cells
            .iter_mut()
            .zip("https://a.ioxhttps://b.io".chars())
        {
            cell.text = c;
        }
        grid.cells[12].foreground = grid.cells[12].background;
        assert_eq!(
            at(&grid, 0, 0).unwrap().target,
            Target::Url("https://a.io".into())
        );
        assert_eq!(
            at(&grid, 0, 18).unwrap().target,
            Target::Url("https://b.io".into())
        );
    }

    #[test]
    fn links_can_wrap_and_paths_can_have_spaces_and_positions() {
        let mut grid = Grid::blank(
            3,
            12,
            deck_protocol::palette::FOREGROUND,
            deck_protocol::palette::BACKGROUND,
        );
        for (cell, c) in grid
            .cells
            .iter_mut()
            .zip("(https://example.com/a).".chars())
        {
            cell.text = c;
        }
        grid.cells[11].style = Style::WRAPPED;
        assert_eq!(
            at(&grid, 1, 3).unwrap().target,
            Target::Url("https://example.com/a".into())
        );
        assert_eq!(
            parse(r"C:\my project\lib.rs:12:4"),
            Some(Target::Path {
                path: r"C:\my project\lib.rs".into(),
                line: 12,
                column: 4
            })
        );
        assert_eq!(parse("javascript://alert"), None);
        assert_eq!(parse("1/3"), None);
        assert_eq!(parse("word"), None);
    }
}
