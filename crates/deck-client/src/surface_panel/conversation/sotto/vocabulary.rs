//! One utterance on the microphone machine. Only explicit project entries
//! may supply arbitrary corrections. Conversation text is untrusted.
use deck_protocol::archive::Message;

const MAX_TERMS: usize = 256;
const AUTOMATIC: usize = 24;

pub(super) fn dictionary(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter(|line| {
            let valid = line.len() <= 192 && !line.chars().any(char::is_control);
            if !valid {
                tracing::warn!("ignoring invalid project dictionary entry");
            }
            valid
        })
        .take(MAX_TERMS)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn contextual(
    project: &[String],
    focus: [&str; 4],
    messages: &[Message],
    visible: &[String],
) -> Vec<String> {
    let mut hints = Hints::default();
    for (index, text) in focus.into_iter().enumerate() {
        hints.scan(text, 6, index < 2);
    }
    for message in messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role.as_str(), "You" | "Agent"))
        .take(6)
    {
        hints.scan(&message.text, 4, false);
    }
    // An unrelated name in a split should never crowd out the conversation.
    for excerpt in visible.iter().take(3) {
        hints.scan(excerpt, 3, false);
    }
    // Sotto handles cross-source spelling conflicts and personal priority.
    // Older daemons can still use the first 64 lines.
    let mut terms: Vec<_> = hints
        .terms
        .iter()
        .filter_map(|term| hints.line(term))
        .collect();
    terms.extend(project.iter().take(MAX_TERMS - terms.len()).cloned());
    terms
}

#[derive(Default)]
struct Hints<'a> {
    terms: Vec<&'a str>,
    files: Vec<&'a str>,
}

impl<'a> Hints<'a> {
    fn scan(&mut self, text: &'a str, budget: usize, selected: bool) {
        let limit = (self.terms.len() + budget).min(AUTOMATIC);
        // Bound work at key-down even for a pasted log. Prefer the newest
        // part, dropping a partial word at the cut.
        let text = if text.len() > 4096 {
            text[text.ceil_char_boundary(text.len() - 4096)..]
                .split_once(char::is_whitespace)
                .map_or("", |(_, tail)| tail)
        } else {
            text
        };
        let selection = selected.then(|| text.trim());
        let mut names = Vec::new();
        let mut start = true;
        for raw in text.split_whitespace() {
            let initial = start;
            start = raw.ends_with(['.', '!', '?', ':']);
            if raw.len() > 512 || raw.contains("://") || raw.contains(['@', '=', '?', '<', '>']) {
                continue;
            }
            if raw.contains('.')
                && let Some((file, stem)) = filename(raw)
            {
                // Even a file beyond the hint budget can make an earlier
                // spelling ambiguous. Keep only slices until we know.
                self.files.push(file);
                self.push(file, limit);
                self.push(stem, limit);
                continue;
            }
            let token = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            if self.terms.len() < limit
                && distinctive(token, initial, raw.contains('`') || selection == Some(raw))
            {
                names.push(token);
            }
        }
        for name in names {
            self.push(name, limit);
        }
    }

    fn push(&mut self, term: &'a str, limit: usize) {
        if self.terms.len() < limit && !self.terms.iter().any(|t| t.eq_ignore_ascii_case(term)) {
            self.terms.push(term);
        }
    }

    fn line(&self, term: &str) -> Option<String> {
        let Some((stem, extension)) = term.rsplit_once('.') else {
            return Some(term.to_owned());
        };
        let spoken = |byte: u8| match byte {
            b'-' | b'_' => b' ',
            _ => byte.to_ascii_lowercase(),
        };
        if self.files.iter().any(|&file| {
            file.len() == term.len()
                && file != term
                && file.bytes().map(spoken).eq(term.bytes().map(spoken))
        }) {
            return None;
        }
        // The recognizer can emit a literal dot and lowercase the stem.
        let words = stem.replace(['-', '_'], " ");
        let mut line = format!("{term} <- {words} dot {extension}, {term}");
        if matches!(
            extension,
            "md" | "rs"
                | "cpp"
                | "hpp"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "css"
                | "html"
                | "txt"
                | "svg"
                | "xml"
                | "wav"
                | "png"
        ) {
            line.push_str(", ");
            line.push_str(&words);
            line.push_str(" dot");
            for letter in extension.chars() {
                line.push(' ');
                line.push(letter);
            }
        }
        Some(line)
    }
}

fn distinctive(token: &str, initial: bool, marked: bool) -> bool {
    (3..=32).contains(&token.len())
        && token.chars().all(|c| c.is_alphabetic() || c == '_')
        && !token.contains("__")
        && (token.contains('_')
            || token.chars().skip(1).any(char::is_uppercase)
            || (token.len() >= 5
                && (marked || (!initial && token.starts_with(char::is_uppercase)))))
}

// Parse either machine's separators, independent of where Deck runs.
// Never send a directory or teach the recognizer a bare stem replacement.
fn filename(token: &str) -> Option<(&str, &str)> {
    const EXTENSIONS: &[&str] = &[
        "rs", "md", "toml", "json", "lock", "yaml", "yml", "txt", "log", "py", "sh", "ps1", "js",
        "jsx", "ts", "tsx", "html", "css", "c", "cc", "cpp", "h", "hpp", "cs", "cmake", "swift",
        "lua", "wav", "flac", "png", "svg", "xml",
    ];
    let token = token.rsplit_once("](").map_or(token, |(_, path)| path);
    let token = token
        .trim_start_matches(['`', '"', '\'', '(', '[', '*'])
        .trim_end_matches(['`', '"', '\'', ')', ']', '*', '.', ',', ';', ':', '!']);
    let base = token.rsplit(['/', '\\']).next()?;
    let base = if let Some((path, line)) = base.split_once("#L") {
        line.parse::<u32>().ok()?;
        path
    } else if let Some((path, location)) = base.split_once(':') {
        if !location.split(':').all(|part| part.parse::<u32>().is_ok()) {
            return None;
        }
        path
    } else {
        base
    };
    let (stem, extension) = base.rsplit_once('.')?;
    if !(2..=32).contains(&stem.len())
        || !stem
            .chars()
            .all(|c| c.is_alphabetic() || matches!(c, '-' | '_'))
        || !stem.starts_with(char::is_alphabetic)
        || !stem.ends_with(char::is_alphabetic)
        || extension.len() > 8
        || !EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some((base, stem))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(project: &[String], focus: [&str; 4], messages: &[Message]) -> Vec<String> {
        contextual(project, focus, messages, &[])
    }

    #[test]
    fn panes_get_three_slots_each_and_cannot_override_a_spelling() {
        let panes = [
            "foo.rs Other.rs Extra.rs YetAnother.rs".into(),
            "Use Crashpad on Wayland.".into(),
        ];
        let terms = contextual(&[], ["Foo.rs", "", "", ""], &[], &panes);
        assert!(
            !terms
                .iter()
                .any(|s| s.contains("foo dot rs") || s.contains("Foo dot rs"))
        );
        assert!(terms.contains(&"Crashpad".to_owned()));
        assert!(!terms.iter().any(|s| s.starts_with("YetAnother")));
    }

    fn message(role: &str, text: &str) -> Message {
        Message {
            id: 1,
            role: role.into(),
            text: text.into(),
        }
    }

    #[test]
    fn both_speakers_contribute_recent_names_and_file_spellings() {
        let messages = [
            message("You", r"See C:\dev\audio\Resampler.cpp:51 and Neovim."),
            message("Tool", "OutputOnly not-a-hint.rs"),
            message("Agent", "Check `src/audio/mix_bus.rs` on Wayland."),
        ];
        let terms = collect(&[], ["", "Use Crashpad", "", ""], &messages);
        assert_eq!(
            terms,
            [
                "Crashpad",
                "mix_bus.rs <- mix bus dot rs, mix_bus.rs, mix bus dot r s",
                "mix_bus",
                "Wayland",
                "Resampler.cpp <- Resampler dot cpp, Resampler.cpp, Resampler dot c p p",
                "Resampler",
                "Neovim"
            ]
        );
    }

    #[test]
    fn skip_prose_urls_and_arbitrary_corrections() {
        let text = "Just ordinary text. User typed CamelCase input_data a32_B abc. \
                    https://example.org/Secret.rs access=PrivateToken person@Domain.com \
                    bad/term:12 <- ordinary";
        assert_eq!(
            collect(&[], [text, "", "", ""], &[]),
            ["CamelCase", "input_data"]
        );
        assert_eq!(
            dictionary("# title\n\n Deck <- decked\n"),
            ["Deck <- decked"]
        );
        assert_eq!(dictionary(&"term\n".repeat(1000)).len(), MAX_TERMS);
    }

    #[test]
    fn an_explicit_selection_can_pick_out_a_plain_word() {
        assert_eq!(collect(&[], ["worktree", "", "", ""], &[]), ["worktree"]);
    }

    #[test]
    fn conflicting_file_spellings_cancel_even_past_the_message_limit() {
        let messages = [
            message("You", "mix-bus.rs"),
            message("Agent", "src/FooBar.rs src/unrelated.rs tests/foobar.rs"),
        ];
        let terms = collect(&[], ["mix_bus.rs", "", "", ""], &messages);
        assert_eq!(
            terms,
            [
                "mix_bus",
                "FooBar",
                "unrelated.rs <- unrelated dot rs, unrelated.rs, unrelated dot r s",
                "unrelated",
                "mix-bus"
            ]
        );
    }

    #[test]
    fn check_all_six_messages_for_conflicts_even_when_the_hints_are_full() {
        let focus = [
            "Main.rs Theme.rs One.rs",
            "Two.rs Three.rs Four.rs",
            "Five.rs Six.rs Seven.rs",
            "Eight.rs Nine.rs Ten.rs",
        ];
        let mut messages = vec![message("You", "theme.rs"), message("Agent", "main.rs")];
        messages.extend((0..5).map(|_| message("You", "ordinary text")));
        let terms = collect(&[], focus, &messages);
        assert!(terms.iter().any(|line| line.starts_with("Theme.rs <-")));
        assert!(!terms.iter().any(|line| line.starts_with("Main.rs <-")));
    }

    #[test]
    fn filenames_must_not_lose_significant_punctuation() {
        let text = ".notes.txt --hidden.rs docs.rs/ MyFile.txt:zone `src/audio.rs:42:3`";
        assert_eq!(
            collect(&[], ["", "", text, ""], &[]),
            ["audio.rs <- audio dot rs, audio.rs, audio dot r s", "audio"]
        );
    }

    #[test]
    fn markdown_source_links_contribute_the_destination_file() {
        let text = "See [label](Sound.rs#L13) and [other](src/Mix.rs#L42)";
        assert_eq!(
            collect(&[], ["", "", text, ""], &[]),
            [
                "Sound.rs <- Sound dot rs, Sound.rs, Sound dot r s",
                "Sound",
                "Mix.rs <- Mix dot rs, Mix.rs, Mix dot r s",
                "Mix"
            ]
        );
    }

    #[test]
    fn repeated_names_do_not_displace_other_hints() {
        let messages = [message(
            "Agent",
            "NeovimUI NeovimUI NeovimUI NeovimUI Wayland",
        )];
        assert_eq!(collect(&[], [""; 4], &messages), ["NeovimUI", "Wayland"]);
    }

    #[test]
    fn bound_work_and_hint_count_on_long_chats() {
        let messages = (b'A'..=b'Z')
            .map(|letter| {
                let suffix = char::from(letter);
                message(
                    "Agent",
                    &format!("One{suffix} Two{suffix} Three{suffix} Four{suffix} Five{suffix}"),
                )
            })
            .collect::<Vec<_>>();
        let draft = format!("StaleHint {} FocusedName", "中".repeat(2000));
        let terms = collect(&[], [&draft, "", "", ""], &messages);
        assert_eq!(terms.len(), AUTOMATIC);
        assert_eq!(terms[0], "FocusedName");
        assert!(!terms.iter().any(|t| t == "StaleHint" || t == "OneA"));
        let project = vec!["Anukari".to_owned(); MAX_TERMS];
        assert_eq!(collect(&project, [""; 4], &messages).len(), MAX_TERMS);
    }
}
