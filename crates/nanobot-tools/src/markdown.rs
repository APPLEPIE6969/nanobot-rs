//! Converting model markdown into Telegram MarkdownV2.
//!
//! A model writes CommonMark: `# Heading`, `**bold**`, `` `code` ``, `- item`.
//! Telegram's MarkdownV2 has no `#` heading, uses a *single* asterisk for bold,
//! and reserves eighteen characters -- so CommonMark sent verbatim renders as
//! literal `**bold**`.
//!
//! Setting `parse_mode` alone is not enough, and is worse than nothing: an
//! unescaped reserved character makes Telegram reject the *whole message*, so
//! the user receives nothing. The text has to be converted, not just labelled.
//!
//! Upstream `nanobot` converts to HTML instead. HTML reserves only three
//! characters and is therefore more forgiving to generate. MarkdownV2 is used
//! here because it is verified working against the live API; if a model answer
//! ever fails to convert, the channel retries as plain text rather than losing
//! the reply.
//!
//! # Order
//!
//! Outside-in, in one pass: code is recognised first and copied with only
//! backslash and backtick escaped, everything else is escaped per character.
//! Doing it the other way round would escape the asterisks that *are* the
//! formatting.
//!
//! Failing to match anything degrades to escaped plain text. A converter that
//! failed outright would lose the reply, which is far worse than showing an
//! underscore.

/// Characters MarkdownV2 reserves.
///
/// Every one of these must be escaped with a backslash outside code, or
/// Telegram rejects the message with "can't parse entities".
const RESERVED: &[char] = &[
    '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}', '.', '!',
];

/// Escapes one character for use outside code.
fn escape(ch: char) -> String {
    if RESERVED.contains(&ch) {
        format!("\\{ch}")
    } else {
        ch.to_string()
    }
}

/// Escapes text inside code, where only the backslash and the backtick matter.
///
/// Escaping a `.` inside a code block would corrupt it, since code is shown
/// literally.
fn escape_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\\' || ch == '`' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Escapes a link target.
///
/// `_` is reserved in MarkdownV2 text but Telegram does not apply that rule
/// inside a URL, and escaping it corrupts links that legitimately contain one.
/// `-` and `.` still need escaping.
fn escape_url(url: &str) -> String {
    url.chars()
        .map(|c| if c == '_' { c.to_string() } else { escape(c) })
        .collect()
}

/// Converts model markdown to MarkdownV2.
pub fn to_markdown_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    // True only when the previous character consumed was a newline. Drives the
    // block-level rules (fence, heading, blockquote) which are meaningless
    // mid-line.
    let mut at_line_start = true;

    while i < chars.len() {
        // Fenced code block: ```lang ... ```.
        //
        // The delimiters are emitted verbatim and only the body is escaped.
        // Escaping the whole block -- which is what this did first -- turns the
        // opening fence into ``\`\`\`rust``, and Telegram then renders the block
        // as prose with visible backslashes instead of code.
        if at_line_start && chars[i] == '`' && count_run(&chars, i, '`') >= 3 {
            let (info, body, next) = take_fenced(&chars, i);
            out.push_str("```");
            out.push_str(&info);
            out.push('\n');
            out.push_str(&escape_code(&body));
            out.push_str("\n```");
            i = next;
            at_line_start = false;
            continue;
        }

        // Inline code. Must be checked before emphasis, or `*` inside the span
        // would be treated as bold.
        if chars[i] == '`' {
            let (span, next) = take_inline_code(&chars, i);
            match span {
                Some(body) => {
                    out.push('`');
                    out.push_str(&escape_code(&body));
                    out.push('`');
                }
                None => out.push_str("\\`"),
            }
            i = next;
            at_line_start = false;
            continue;
        }

        // ATX heading: `#` runs at the start of a line. CommonMark has six
        // levels; MarkdownV2 has none, so the text becomes bold and the hashes
        // are dropped.
        if at_line_start && chars[i] == '#' {
            let run = count_run(&chars, i, '#');
            if run <= 6 {
                let mut j = i + run;
                while j < chars.len() && chars[j] == ' ' {
                    j += 1;
                }
                if j < chars.len() && chars[j] != '\n' {
                    let (line, next) = take_line(&chars, j);
                    out.push('*');
                    out.push_str(&to_markdown_v2(line.trim_end()));
                    out.push('*');
                    i = next;
                    at_line_start = false;
                    continue;
                }
            }
        }

        // Bold: **text** or __text__.
        if chars[i] == '*' || chars[i] == '_' {
            let marker = chars[i];
            if count_run(&chars, i, marker) >= 2 {
                let (body, next) = take_delimited(&chars, i, marker, 2);
                if let Some(body) = body {
                    // MarkdownV2 bold is a single asterisk.
                    out.push('*');
                    // Recursive: a bold span may contain code or a link, and
                    // escaping it flat turns `**`code`**` into literal
                    // backslashes instead of formatted text.
                    out.push_str(&to_markdown_v2(&body));
                    out.push('*');
                    i = next;
                    at_line_start = false;
                    continue;
                }
            }
            // Italic: *text* or _text_.
            if count_run(&chars, i, marker) == 1 {
                if let (Some(body), next) = take_delimited(&chars, i, marker, 1) {
                    out.push('_');
                    out.push_str(&to_markdown_v2(&body));
                    out.push('_');
                    i = next;
                    at_line_start = false;
                    continue;
                }
            }
        }

        // Strikethrough: ~~text~~.
        if chars[i] == '~' && count_run(&chars, i, '~') >= 2 {
            if let (Some(body), next) = take_delimited(&chars, i, '~', 2) {
                out.push('~');
                out.push_str(&to_markdown_v2(&body));
                out.push('~');
                i = next;
                at_line_start = false;
                continue;
            }
        }

        // Link: [text](url).
        if chars[i] == '[' {
            if let Some((text_part, url, next)) = take_link(&chars, i) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    out.push('[');
                    out.push_str(&to_markdown_v2(&text_part));
                    out.push_str("](");
                    out.push_str(&escape_url(&url));
                    out.push(')');
                } else {
                    // Not a safe scheme: show it rather than make it clickable.
                    out.push_str(&to_markdown_v2(&text_part));
                }
                i = next;
                at_line_start = false;
                continue;
            }
        }

        // Blockquote: `> ` at line start. MarkdownV2 keeps the marker, so it is
        // emitted unescaped while the rest of the line is escaped normally.
        if at_line_start && chars[i] == '>' {
            out.push('>');
            i += 1;
            continue;
        }

        let ch = chars[i];
        out.push_str(&escape(ch));
        at_line_start = ch == '\n';
        i += 1;
    }

    out
}

/// Counts how many times `ch` repeats starting at `i`.
fn count_run(chars: &[char], i: usize, ch: char) -> usize {
    chars[i..].iter().take_while(|c| **c == ch).count()
}

/// Consumes to the end of the line, returning the text and the index after it.
fn take_line(chars: &[char], from: usize) -> (String, usize) {
    let end = chars[from..]
        .iter()
        .position(|c| *c == '\n')
        .map(|p| from + p)
        .unwrap_or(chars.len());
    (chars[from..end].iter().collect(), end)
}

/// Consumes a fenced code block, returning its info string, its body, and the
/// index after the closing fence.
///
/// The caller re-emits the fences itself so they survive unescaped; only the
/// body needs escaping, and escaping the fences would stop Telegram recognising
/// the block at all.
///
/// An unterminated fence consumes to end of input. Refusing it would leave the
/// opening ``` as a stray literal and the code would render as prose, which is
/// what an unterminated fence almost certainly is.
fn take_fenced(chars: &[char], start: usize) -> (String, String, usize) {
    let mut i = start + count_run(chars, start, '`');
    let info: String = chars[i..].iter().take_while(|c| **c != '\n').collect();
    while i < chars.len() && chars[i] != '\n' {
        i += 1;
    }
    if i < chars.len() {
        i += 1;
    }

    let body_start = i;
    let mut end = chars.len();
    while i < chars.len() {
        if chars[i] == '`' && count_run(chars, i, '`') >= 3 {
            end = i;
            i += count_run(chars, i, '`');
            break;
        }
        i += 1;
    }
    let body: String = chars[body_start..end].iter().collect();
    (info, body, i)
}

/// Consumes `` `text` `` when the span is terminated on this line.
///
/// Returns `None` for an unterminated backtick, which is a literal rather than
/// the start of code.
fn take_inline_code(chars: &[char], start: usize) -> (Option<String>, usize) {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '`' => return (Some(chars[start + 1..i].iter().collect()), i + 1),
            '\n' => return (None, start + 1),
            _ => i += 1,
        }
    }
    (None, start + 1)
}

/// Consumes `marker` * width + body + the same marker run.
///
/// Returns `None` when the closing run is missing, so an unpaired `*` stays
/// literal instead of swallowing the rest of the message.
fn take_delimited(
    chars: &[char],
    start: usize,
    marker: char,
    width: usize,
) -> (Option<String>, usize) {
    let mut i = start;
    while i < chars.len() && chars[i] == marker {
        i += 1;
    }
    if i - start < width {
        return (None, start + 1);
    }
    let body_start = i;
    while i < chars.len() {
        if chars[i] == marker && count_run(chars, i, marker) >= width {
            if i == body_start {
                // Nothing between the markers: `**` alone is not emphasis.
                return (None, start + 1);
            }
            let body: String = chars[body_start..i].iter().collect();
            let mut end = i;
            while end < chars.len() && chars[end] == marker {
                end += 1;
            }
            return (Some(body), end);
        }
        i += 1;
    }
    (None, start + 1)
}

/// Consumes `[text](url)`.
fn take_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let close = chars[start..].iter().position(|c| *c == ']')? + start;
    if close + 1 >= chars.len() || chars[close + 1] != '(' {
        return None;
    }
    let paren = chars[close + 2..].iter().position(|c| *c == ')')? + close + 2;
    Some((
        chars[start + 1..close].iter().collect(),
        chars[close + 2..paren].iter().collect(),
        paren + 1,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_becomes_a_single_asterisk() {
        assert_eq!(to_markdown_v2("a **bold** word"), "a *bold* word");
    }

    #[test]
    fn a_heading_loses_its_hashes_and_becomes_bold() {
        assert_eq!(to_markdown_v2("# How Force Works"), "*How Force Works*");
        assert_eq!(to_markdown_v2("### 1. First Law"), "*1\\. First Law*");
    }

    #[test]
    fn plain_prose_escapes_reserved_characters() {
        // An unescaped `.` makes Telegram reject the whole message.
        assert_eq!(
            to_markdown_v2("Hello. How are you?"),
            "Hello\\. How are you?"
        );
    }

    #[test]
    fn inline_code_keeps_its_dots_unescaped() {
        assert_eq!(to_markdown_v2("use `a.b` here"), "use `a.b` here");
    }

    #[test]
    fn code_inside_bold_is_not_escaped_twice() {
        assert_eq!(to_markdown_v2("**`x_y`**"), "*`x_y`*");
    }

    #[test]
    fn a_fenced_block_survives_whole() {
        let text = "before\n```rust\nlet x = a.b;\n```\nafter";
        let out = to_markdown_v2(text);
        assert!(out.contains("```rust"), "{out}");
        assert!(out.contains("a.b"), "code must stay literal: {out}");
        assert!(out.contains("before"), "{out}");
        assert!(out.contains("after"), "{out}");
        // The text before the fence must appear exactly once, not be
        // re-emitted into the middle of the message.
        assert_eq!(out.matches("before").count(), 1, "{out}");
    }

    #[test]
    fn an_unpaired_asterisk_stays_literal() {
        assert_eq!(to_markdown_v2("2 * 3 = 6"), "2 \\* 3 \\= 6");
    }

    #[test]
    fn italic_single_underscore_is_preserved() {
        assert_eq!(to_markdown_v2("an _italic_ word"), "an _italic_ word");
    }

    #[test]
    fn strikethrough_survives() {
        assert_eq!(to_markdown_v2("~~gone~~"), "~gone~");
    }

    #[test]
    fn a_link_keeps_its_url() {
        assert_eq!(
            to_markdown_v2("see [docs](https://ex.com/a_b)"),
            "see [docs](https://ex\\.com/a_b)"
        );
    }

    #[test]
    fn an_unsafe_link_scheme_is_not_made_clickable() {
        let out = to_markdown_v2("[click](javascript:alert)");
        assert!(!out.contains("]("), "unsafe scheme was linked: {out}");
    }

    #[test]
    fn a_list_marker_is_escaped_but_the_text_is_not_lost() {
        assert_eq!(to_markdown_v2("- first\n- second"), "\\- first\n\\- second");
    }

    #[test]
    fn a_blockquote_keeps_its_marker() {
        assert_eq!(to_markdown_v2("> quoted"), "> quoted");
    }

    #[test]
    fn a_realistic_model_answer_converts_without_residue() {
        // Shaped like the answer that prompted this.
        let text = "# How Force Works\n\nIn physics, a **force** is a push.\n\n\
                    ### 1. First Law\nAn object at rest stays at rest.\n\n\
                    $$F = m \\times a$$\n\n- **Magnitude** (how strong)\n";
        let out = to_markdown_v2(text);
        assert!(!out.contains("**"), "double asterisks survive: {out}");
        assert!(out.contains("*force*"), "{out}");
        assert!(!out.contains("\n#"), "hash heading survives: {out}");
        // Every reserved char outside code must be escaped. Checked as "not
        // preceded by a backslash", not as "the character is absent" -- an
        // escaped `\.` still contains a `.` as a substring.
        for line in out.lines().filter(|l| !l.trim_start().starts_with("```")) {
            for (i, ch) in line.chars().enumerate() {
                if ch == '.' || ch == '!' {
                    let escaped = i > 0 && line.chars().nth(i - 1) == Some('\\');
                    assert!(escaped, "unescaped '{ch}' in: {line}");
                }
            }
        }
    }
}
