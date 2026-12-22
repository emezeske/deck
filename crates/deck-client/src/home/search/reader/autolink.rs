//! Agents often name a file without Markdown link syntax, as a bare
//! `file://` address or a path in backticks. Rewrite those into ordinary
//! links before rendering, so they open and copy like any other link.
use super::{links, resolve};
use markdown::{ParseOptions, mdast::Node};
use std::{borrow::Cow, ops::Range};

/// `source` with the files it names written as Markdown links. Code blocks
/// and existing links stay as they are. `directory` is the session's.
pub(super) fn files<'a>(source: &'a str, directory: &str) -> Cow<'a, str> {
    let mut found = Vec::new();
    for range in paragraphs(source) {
        let text = &source[range.clone()];
        // Parsing takes about 0.4 ms per KB, and this runs on the UI thread
        // for every streamed update. Only parse paragraphs that need it.
        let mut candidate = false;
        for word in text.split(|c: char| c.is_whitespace() || c == '`') {
            prose(word, directory, |_, _| candidate = true);
        }
        if !candidate {
            continue;
        }
        // The parser panics on some inputs (wooorm/markdown-rs#275). The
        // renderer guards against that too and then shows plain text.
        let parsed = std::panic::catch_unwind(|| markdown::to_mdast(text, &ParseOptions::gfm()));
        let Ok(Ok(root)) = parsed else {
            return source.into();
        };
        let first = found.len();
        collect(&root, text, directory, &mut found);
        for (link, _) in &mut found[first..] {
            *link = range.start + link.start..range.start + link.end;
        }
    }
    let mut output = String::with_capacity(source.len());
    let mut copied = 0;
    for (range, destination) in found {
        // These would turn the link into an image or escape its bracket.
        if source[..range.start].ends_with(['!', '\\']) {
            continue;
        }
        output.push_str(&source[copied..range.start]);
        output.push('[');
        output.push_str(&source[range.clone()]);
        output.push_str("](<");
        output.push_str(&destination.replace('\\', r"\\"));
        output.push_str(">)");
        copied = range.end;
    }
    if copied == 0 {
        return source.into();
    }
    output.push_str(&source[copied..]);
    output.into()
}

/// Runs of lines between blank lines, without code blocks. Each starts after
/// its indentation: parsed alone, a paragraph indented under a list item
/// would otherwise look like code. When in doubt this leaves text out, since
/// link syntax inside a code block would show as is.
fn paragraphs(source: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut open: Option<usize> = None;
    let mut fence: Option<&str> = None;
    let mut list = false;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let content = line.trim_start();
        let indent = line.len() - content.len();
        if let Some(marker) = fence {
            let end = line.trim_matches(|c: char| c.is_whitespace() || c == '>');
            if end.starts_with(marker) && end.trim_start_matches(&marker[..1]).is_empty() {
                fence = None;
            }
            continue;
        }
        let (body, item) = unprefixed(content);
        let marker = fence_marker(body);
        if content.is_empty() || marker.is_some() {
            found.extend(open.take().map(|from| from..start));
            fence = marker;
            list |= item;
            continue;
        }
        if open.is_none() {
            let code = if list { 8 } else { 4 };
            if indent >= code || line[..indent].contains('\t') {
                continue;
            }
            list &= indent > 0;
            open = Some(start + indent);
        }
        list |= item;
    }
    found.extend(open.map(|from| from..source.len()));
    found
}

/// A line without its quote and list markers, and whether it had a list one.
fn unprefixed(mut line: &str) -> (&str, bool) {
    let mut item = false;
    loop {
        line = line.trim_start();
        let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let numbered = digits > 0 && line[digits..].starts_with(['.', ')']);
        let marker = if numbered { digits + 1 } else { 1 };
        if let Some(rest) = line.strip_prefix('>') {
            line = rest;
        } else if (numbered || line.starts_with(['-', '*', '+']))
            && line[marker..].starts_with(char::is_whitespace)
        {
            line = &line[marker..];
            item = true;
        } else {
            return (line, item);
        }
    }
}

fn fence_marker(line: &str) -> Option<&str> {
    let first = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = line.trim_start_matches(first);
    let length = line.len() - rest.len();
    // Backticks later on the line make it inline code instead.
    (length >= 3 && !(first == '`' && rest.contains('`'))).then(|| &line[..length])
}

fn collect(node: &Node, source: &str, directory: &str, found: &mut Vec<(Range<usize>, String)>) {
    match node {
        Node::Link(_) | Node::LinkReference(_) => {}
        Node::InlineCode(code) => {
            if let Some(position) = &code.position
                && let Some(destination) = destination(&code.value, directory)
            {
                found.push((position.start.offset..position.end.offset, destination));
            }
        }
        Node::Text(text) => {
            let Some(position) = &text.position else {
                return;
            };
            // Use the source rather than the node's value, whose offsets
            // differ once it holds an escape or a wrapped quote.
            let start = position.start.offset;
            let Some(text) = source.get(start..position.end.offset) else {
                return;
            };
            for word in text.split_whitespace() {
                prose(word, directory, |part, destination| {
                    let from = start + part.as_ptr().addr() - text.as_ptr().addr();
                    found.push((from..from + part.len(), destination));
                });
            }
        }
        _ => {
            for child in node.children().into_iter().flatten() {
                collect(child, source, directory, found);
            }
        }
    }
}

fn prose<'a>(word: &'a str, directory: &str, mut link: impl FnMut(&'a str, String)) {
    let mut add = |part: &'a str| {
        let part = part.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'']);
        if let Some(destination) = destination(part, directory) {
            link(part, destination);
        }
    };
    // A file address may contain punctuation that separates paths.
    if let Some(at) = word.find("file://")
        && !word[..at].contains(char::is_alphanumeric)
    {
        add(&word[at..]);
    } else {
        word.split(['(', ')', '"', '\'', ',', ';', '\u{2014}', '\u{2192}'])
            .for_each(add);
    }
}

/// The link destination for text that names a file or a web address. Names
/// without a folder are left alone: they are usually shorthand for a file
/// elsewhere in the project, and would open the wrong one.
fn destination(text: &str, directory: &str) -> Option<String> {
    if text.contains(|c: char| c.is_whitespace() || "<>[]{}|*\"`$\u{2026}".contains(c)) {
        return None;
    }
    if text.contains("://") {
        return resolve(text, directory).map(|_| text.to_owned());
    }
    if !text.contains(['/', '\\'])
        || text.starts_with(['~', '-'])
        || text.contains(['=', '?', ',', ';'])
        || text.contains("...")
    {
        return None;
    }
    // A range such as file.rs:12-20 opens at its first line.
    let text = match text.rsplit_once('-') {
        Some((start, end))
            if number(end) && start.rsplit_once(':').is_some_and(|(_, line)| number(line)) =>
        {
            start
        }
        _ => text,
    };
    let (path, line) = match text.rsplit_once("#L") {
        Some((path, line)) if number(line) => (path, Some(line)),
        _ => (text, None),
    };
    // The destination is decoded when followed, unlike the literal text.
    let mut destination = path.replace('%', "%25").replace('#', "%23");
    if let Some(line) = line {
        destination.push_str("#L");
        destination.push_str(line);
    }
    let links::Target::Path { path: file, .. } = resolve(&destination, directory)? else {
        return None;
    };
    // example.com/page.html is a web address and 1.5/2.x is not a path.
    let first = path.split(['/', '\\']).next().unwrap_or_default();
    if !first.starts_with('.') && first.contains('.') {
        return None;
    }
    let name = file.rsplit(['/', '\\']).next()?;
    let extension = name.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.len() <= 10
            && extension.chars().all(|c| c.is_ascii_alphanumeric())
            && extension.contains(|c: char| c.is_ascii_alphabetic())
    });
    (extension || matches!(name, "Makefile" | "Dockerfile")).then_some(destination)
}

fn number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_named_without_link_syntax_become_links() {
        for (source, expected) in [
            (
                "opened it: `tmp/audition-gain/listen.html`. It",
                "opened it: [`tmp/audition-gain/listen.html`](<tmp/audition-gain/listen.html>). It",
            ),
            (
                "version:\n\nfile:///Users/me/wt-C9/tmp/a_b/listen.html\n\n**Where**",
                "version:\n\n[file:///Users/me/wt-C9/tmp/a_b/listen.html](<file:///Users/me/wt-C9/tmp/a_b/listen.html>)\n\n**Where**",
            ),
            (
                "See **file:///a/x.html** (or src/a.rs:12, `src/b.rs:3-9`).",
                "See **[file:///a/x.html](<file:///a/x.html>)** (or [src/a.rs:12](<src/a.rs:12>), [`src/b.rs:3-9`](<src/b.rs:3>)).",
            ),
            (
                "| File |\n|---|\n| `docs/a.md#L4` |",
                "| File |\n|---|\n| [`docs/a.md#L4`](<docs/a.md#L4>) |",
            ),
            (
                "> quoted\n> é ./x/50%#1.txt",
                "> quoted\n> é [./x/50%#1.txt](<./x/50%25%231.txt>)",
            ),
            (
                "1. one\n\n    in `src/a.rs`\n\n```\nsrc/b.rs\n```\nand src/c.rs",
                "1. one\n\n    in [`src/a.rs`](<src/a.rs>)\n\n```\nsrc/b.rs\n```\nand [src/c.rs](<src/c.rs>)",
            ),
            (r"`C:\work\a.rs`", r"[`C:\work\a.rs`](<C:\\work\\a.rs>)"),
            (
                "`http://localhost:3000/`",
                "[`http://localhost:3000/`](<http://localhost:3000/>)",
            ),
        ] {
            assert_eq!(files(source, "/project"), expected);
        }
    }

    #[test]
    fn code_blocks_links_and_ordinary_words_stay_as_written() {
        for source in [
            "```\nopen tmp/a.html\nfile:///a/b.html\n```",
            "    file:///a/b.html",
            "Text\n\n    file:///a/b.html\n\n    `src/a.rs`",
            "- item\n\n  ````sh\n  ```\n\n  open tmp/a.html\n  ````",
            "- ~~~\n  src/a.rs\n  ~~~",
            "> ```\n> src/a.rs\n> ```",
            "[page](tmp/a.html) and [`tmp/a.html`](<tmp/a.html>)",
            "https://example.com/a.html and <https://example.com/b.html>",
            "and/or, 1/3, 1.5/2.x, `origin/main`, `application/json`, example.com/a.html",
            "`cargo test src/a.rs` `src/*.rs` `~/a.md` `reader.rs` `--path=src/a.rs` `src/.../a.rs`",
            "`file://host/a.html` `custom://a/b.html` !`src/a.png`",
        ] {
            assert_eq!(files(source, "/project"), source);
        }
        // Without the session's directory a relative path opens nothing.
        assert_eq!(files("`src/a.rs`", ""), "`src/a.rs`");
    }
}
