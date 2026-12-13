//! Turns a GitHub release's Markdown into sections Slint can draw: a plain
//! heading over a body in the small, fully escaped Markdown `StyledText` reads.

/// A heading from the notes and the lines under it.
#[derive(Debug, PartialEq, Eq)]
pub struct Section {
    pub heading: String,
    /// Safe Markdown: only bullets, bold, inline code and http(s) links.
    pub body: String,
}

/// Deeper bullets sit at this depth.
const MAX_DEPTH: usize = 3;

pub fn sections(markdown: &str) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut current = Section {
        heading: String::new(),
        body: String::new(),
    };
    // The last line's bullet depth, if it was a bullet.
    let mut last_bullet: Option<usize> = None;
    // Inside the release page's Install steps, which mean nothing in Lily itself.
    let mut skip = false;
    for line in markdown.lines() {
        let line = line.trim_end_matches(blank);
        let trimmed = line.trim_start_matches(blank);
        // Blank, or HTML such as the release page's banner.
        if trimmed.is_empty() || trimmed.starts_with('<') {
            continue;
        }
        if let Some(heading) = heading(trimmed) {
            let done = std::mem::replace(
                &mut current,
                Section {
                    heading: heading.to_owned(),
                    body: String::new(),
                },
            );
            if !skip && (!done.heading.is_empty() || !done.body.is_empty()) {
                sections.push(done);
            }
            skip = heading == "Install";
            last_bullet = None;
            continue;
        }
        if skip {
            continue;
        }
        let body = &mut current.body;
        match bullet(line) {
            Some((indent, text)) => {
                // A jump of more than one level would read as a code block.
                let depth = (indent / 2)
                    .min(last_bullet.map_or(0, |d| d + 1))
                    .min(MAX_DEPTH);
                if !body.is_empty() {
                    body.push('\n');
                }
                for _ in 0..depth {
                    body.push_str("  ");
                }
                body.push_str("- ");
                inline(text, body, Allow::ALL);
                last_bullet = Some(depth);
            }
            None => {
                if !body.is_empty() {
                    // A blank line so the text doesn't join the bullet above.
                    body.push_str(if last_bullet.is_some() { "\n\n" } else { "\n" });
                }
                inline(trimmed, body, Allow::ALL);
                last_bullet = None;
            }
        }
    }
    if !skip && (!current.heading.is_empty() || !current.body.is_empty()) {
        sections.push(current);
    }
    sections
}

/// `# Title` up to `###### Title`, without the hashes.
fn heading(line: &str) -> Option<&str> {
    let text = line.trim_start_matches('#');
    let level = line.len() - text.len();
    if !(1..=6).contains(&level) || !(text.is_empty() || text.starts_with(' ')) {
        return None;
    }
    let text = text.trim();
    // Closing hashes count only after a space, so `C#` keeps its own.
    Some(match text.trim_end_matches('#') {
        open if open.is_empty() || open.ends_with(' ') => open.trim_end(),
        _ => text,
    })
}

/// `- item`, `* item` or `+ item`, with its indent; none for an empty one.
fn bullet(line: &str) -> Option<(usize, &str)> {
    let text = line.trim_start_matches(' ');
    let rest = text
        .strip_prefix(['-', '*', '+'])?
        .strip_prefix(' ')?
        .trim_matches(blank);
    (!rest.is_empty()).then_some((line.len() - text.len(), rest))
}

/// Space or a control character, which `push` turns into a space; at a line's
/// start either could indent it into a code block.
fn blank(c: char) -> bool {
    c.is_whitespace() || c.is_control()
}

#[derive(Clone, Copy)]
struct Allow {
    bold: bool,
    link: bool,
}

impl Allow {
    const ALL: Self = Self {
        bold: true,
        link: true,
    };
}

/// The last search for one marker, so a line of unmatched openers is still
/// read once rather than once per opener.
#[derive(Default)]
struct Finder(Option<(usize, Option<usize>)>);

impl Finder {
    fn find(&mut self, text: &str, from: usize, needle: &str) -> Option<usize> {
        match self.0 {
            // Nothing starts between the last search's start and its find.
            Some((start, found)) if start <= from && found.is_none_or(|at| at >= from) => found,
            _ => {
                let found = text[from..].find(needle).map(|at| from + at);
                self.0 = Some((from, found));
                found
            }
        }
    }
}

/// Writes `text` with its bold, code and links kept and everything else escaped.
fn inline(text: &str, out: &mut String, allow: Allow) {
    let [mut ticks, mut stars, mut unders, mut brackets, mut parens]: [Finder; 5] =
        Default::default();
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        let rest = &text[i..];
        if c == '`' {
            if let Some(end) = ticks.find(text, i + 1, "`").filter(|&end| end > i + 1) {
                out.push('`');
                push(&text[i + 1..end], out, false);
                out.push('`');
                i = end + 1;
                continue;
            }
        } else if allow.bold && (rest.starts_with("**") || rest.starts_with("__")) {
            let found = if c == '*' { &mut stars } else { &mut unders };
            if let Some(end) = found.find(text, i + 2, &rest[..2]) {
                let inner = text[i + 2..end].trim();
                if !inner.is_empty() {
                    out.push_str("**");
                    inline(
                        inner,
                        out,
                        Allow {
                            bold: false,
                            ..allow
                        },
                    );
                    out.push_str("**");
                    i = end + 2;
                    continue;
                }
            }
        } else if allow.link && c == '[' {
            let link = brackets
                .find(text, i + 1, "]")
                .filter(|&close| text[close + 1..].starts_with('('))
                .and_then(|close| {
                    let end = parens.find(text, close + 2, ")")?;
                    let label = text[i + 1..close].trim();
                    let url = web_url(&text[close + 2..end])?;
                    (!label.is_empty()).then_some((label, url, end))
                });
            if let Some((label, url, end)) = link {
                out.push('[');
                inline(
                    label,
                    out,
                    Allow {
                        link: false,
                        ..allow
                    },
                );
                out.push_str("](");
                out.push_str(url.as_str());
                out.push(')');
                i = end + 1;
                continue;
            }
        } else if allow.link
            && (rest.starts_with("https://") || rest.starts_with("http://"))
            && !text[..i].ends_with(char::is_alphanumeric)
        {
            let run = &rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())];
            let raw = run.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '>', '\'', '"']);
            if let Some(url) = web_url(raw) {
                out.push('[');
                push(raw, out, true);
                out.push_str("](");
                out.push_str(url.as_str());
                out.push(')');
                i += raw.len();
            } else {
                // Skipped whole, so a long run isn't scanned again from each letter.
                push(run, out, true);
                i += run.len();
            }
            continue;
        }
        push(&rest[..c.len_utf8()], out, true);
        i += c.len_utf8();
    }
}

/// An http(s) link that sits in `(..)` as is and opens in the browser.
fn web_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && !url
            .as_str()
            .contains(['\\', '(', ')', '<', '>', '"', ' ', '`']))
    .then_some(url)
}

/// Turns control characters, a lone `\r` among them, into spaces so nothing
/// starts a new block; `escape` keeps punctuation from reading as Markdown.
fn push(text: &str, out: &mut String, escape: bool) {
    for c in text.chars() {
        if c.is_control() {
            out.push(' ');
        } else {
            if escape && c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(markdown: &str) -> String {
        let mut found = sections(markdown);
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0).body
    }

    fn renders(markdown: &str) {
        for section in sections(markdown) {
            if let Err(e) = slint::StyledText::from_markdown(&section.body) {
                panic!("{:?} did not render: {e}", section.body);
            }
        }
    }

    #[test]
    fn splits_a_release_into_sections() {
        let notes = "Intro line\r\n\r\n## What's Changed\r\n* feat: Lyrics by @someone in https://github.com/Visxoz/lily/pull/1\r\n- **Faster** start, `cargo` too\r\n\r\n### Fixes ###\r\n+ Nothing\r\n\r\n**Full Changelog**: https://github.com/Visxoz/lily/compare/v1.0.0...v1.1.0";
        let found = sections(notes);
        assert_eq!(
            found,
            [
                Section {
                    heading: String::new(),
                    body: "Intro line".into(),
                },
                Section {
                    heading: "What's Changed".into(),
                    body: "- feat\\: Lyrics by \\@someone in [https\\:\\/\\/github\\.com\\/Visxoz\\/lily\\/pull\\/1](https://github.com/Visxoz/lily/pull/1)\n- **Faster** start\\, `cargo` too".into(),
                },
                Section {
                    heading: "Fixes".into(),
                    body: "- Nothing\n\n**Full Changelog**\\: [https\\:\\/\\/github\\.com\\/Visxoz\\/lily\\/compare\\/v1\\.0\\.0\\.\\.\\.v1\\.1\\.0](https://github.com/Visxoz/lily/compare/v1.0.0...v1.1.0)".into(),
                },
            ]
        );
        renders(notes);
    }

    #[test]
    fn reads_headings_as_markdown_does() {
        assert_eq!(heading("## Learn C#"), Some("Learn C#"));
        assert_eq!(heading("# Done #"), Some("Done"));
        assert_eq!(heading("#123 fixed"), None);
        assert_eq!(heading("####### seven"), None);
    }

    #[test]
    fn keeps_only_web_links() {
        assert_eq!(
            body("[site](https://example.com/a) [bad](javascript:alert(1)) [file](file:///c:/x)"),
            "[site](https://example.com/a) \\[bad\\]\\(javascript\\:alert\\(1\\)\\) \\[file\\]\\(file\\:\\/\\/\\/c\\:\\/x\\)"
        );
        assert_eq!(
            body("(see http://a.com/x)."),
            "\\(see [http\\:\\/\\/a\\.com\\/x](http://a.com/x)\\)\\."
        );
        assert_eq!(body("xhttps://a.com"), "xhttps\\:\\/\\/a\\.com", "mid-word");
        assert_eq!(
            body("[](https://a.com)"),
            "\\[\\]\\([https\\:\\/\\/a\\.com](https://a.com/)\\)"
        );
    }

    #[test]
    fn escapes_what_it_does_not_keep() {
        assert_eq!(body("a <u>x</u> **open"), "a \\<u\\>x\\<\\/u\\> \\*\\*open");
        assert_eq!(body("`` and"), "\\`\\` and");
        assert_eq!(
            body("1. one\n> quote\n---"),
            "1\\. one\n\\> quote\n\\-\\-\\-"
        );
        assert_eq!(body("a\rb"), "a b", "a lone CR can't start a block");
        assert_eq!(
            body("**[x](https://a.com) `y`**"),
            "**[x](https://a.com/) `y`**"
        );
        assert_eq!(body("`<b>**`"), "`<b>**`", "code is literal");
    }

    #[test]
    fn drops_the_banner_and_install_steps() {
        let headings = |notes: &str| -> Vec<String> {
            sections(notes).into_iter().map(|s| s.heading).collect()
        };
        let release = "<img src=\"x\">\r\n\r\n## Top Features\r\n\r\n- **Bold**\r\n\r\n## Install\r\n\r\n<p>buttons</p>\r\n**Windows**";
        assert_eq!(headings(release), ["Top Features"]);
        assert_eq!(
            headings(&release.replace("<img src=\"x\">", "")),
            ["Top Features"],
            "no banner"
        );
        assert_eq!(
            headings("## Install\n\nSteps\n\n## Changelog\n\n- Fix"),
            ["Changelog"],
            "Install in the middle"
        );
        assert!(sections("<img>\n\n").is_empty());
        assert!(sections("<img>\n\n## Install\n\nSteps").is_empty());
    }

    #[test]
    fn nests_bullets_one_level_at_a_time() {
        assert_eq!(
            body("Text\n      - deep first\n  - b\n        - c\n- d\nafter"),
            "Text\n- deep first\n  - b\n    - c\n- d\n\nafter"
        );
    }

    #[test]
    fn survives_hostile_notes() {
        let long = 200_000;
        let cases = [
            "`".repeat(long),
            "**".repeat(long),
            "_".repeat(long),
            "[".repeat(long) + "](",
            "[a](".repeat(long / 4),
            "http://[".repeat(long / 8),
            "https://a.com/".repeat(long / 14),
            "- ".repeat(long),
            "#".repeat(long),
            "\n  - x".repeat(long / 6),
            "\u{0}\u{7f}\r\t\u{202e}".repeat(long / 5),
        ];
        for case in &cases {
            renders(case);
        }
    }
}
