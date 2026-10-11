//! Converting model markdown into Telegram HTML.
//!
//! Upstream `nanobot/channels/telegram/runtime.py::_markdown_to_telegram_html`
//! uses HTML parse mode, not MarkdownV2, and this follows it. HTML is the right
//! target here: MarkdownV2 reserves eighteen characters, so *any* unescaped one
//! makes Telegram reject the entire message. HTML reserves three -- `&`, `<`,
//! `>` -- and a converter that escapes only those has far less room to be wrong.
//!
//! That difference is the whole reason a message can render perfectly in
//! upstream nanobot and arrive as literal `**bold**` in this port.
//!
//! # Order
//!
//! Code is extracted to placeholders *first* and restored last. Every later step
//! rewrites text, and running them over code would escape its `<` and turn a
//! working snippet into broken markup. Headings insert a marker rather than a
//! tag, because the marker must survive the HTML-escaping step that follows.
//!
//! Failing to match anything degrades to escaped plain text. A converter that
//! threw would lose the reply entirely, and rendering `**bold**` literally is a
//! far smaller failure than sending nothing.

/// Escapes the three characters HTML reserves.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Placeholder sentinel. Chosen because it cannot appear in model output.
const CB: &str = "\u{0}CB";
const IC: &str = "\u{0}IC";
const B_OPEN: &str = "\u{0}B";
const B_CLOSE: &str = "\u{0}/B";

/// Converts model markdown to Telegram HTML.
pub fn to_telegram_html(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut inlines: Vec<String> = Vec::new();
    let mut out = text.to_string();

    // 1. Fenced code blocks, taken out before anything else touches them.
    out = extract_fenced(&out, &mut blocks);

    // 2. Inline code.
    out = extract_inline(&out, &mut inlines);

    // 3. Headings. A marker rather than `<b>`, because the HTML-escaping step
    //    runs next and would escape the tag's own angle brackets.
    out = headings(&out);

    // 4. Blockquote markers lose the `>`; the text follows.
    out = strip_blockquote(&out);

    // 5. Escape, so later substitutions inject real tags rather than
    //    user-supplied angle brackets becoming markup.
    out = escape_html(&out);

    // 6. Links, then bold, italic, strikethrough. Links first so nested
    //    formatting inside the label still converts.
    out = links(&out);
    out = bold(&out);
    out = italic(&out);
    out = strikethrough(&out);

    // 7. Bullets: `- item` becomes `• item`.
    out = bullets(&out);

    // 8. Restore code, already escaped as code.
    for (i, code) in inlines.iter().enumerate() {
        out = out.replace(
            &format!("{IC}{i}\u{0}"),
            &format!("<code>{}</code>", escape_html(code)),
        );
    }
    for (i, block) in blocks.iter().enumerate() {
        out = out.replace(
            &format!("{CB}{i}\u{0}"),
            &format!("<pre><code>{}</code></pre>", escape_html(block)),
        );
    }

    // 9. Restore heading emphasis.
    out = out.replace(B_OPEN, "<b>").replace(B_CLOSE, "</b>");
    out
}

/// Replaces ```lang\n...\n``` with placeholders, returning the content.
fn extract_fenced(text: &str, blocks: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let at_line_start = i == 0 || chars[i - 1] == '\n';
        if at_line_start && chars[i] == '`' && run_len(&chars, i, '`') >= 3 {
            let mut j = i + run_len(&chars, i, '`');
            // Info string is dropped: Telegram has no per-block language tag.
            while j < chars.len() && chars[j] != '\n' {
                j += 1;
            }
            if j < chars.len() {
                j += 1;
            }
            let body_start = j;
            while j < chars.len() {
                if chars[j] == '`' && run_len(&chars, j, '`') >= 3 {
                    break;
                }
                j += 1;
            }
            let body: String = chars[body_start..j.min(chars.len())].iter().collect();
            let index = blocks.len();
            blocks.push(body);
            out.push_str(&format!("{CB}{index}\u{0}"));
            i = if j < chars.len() {
                j + run_len(&chars, j, '`')
            } else {
                j
            };
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Replaces `text` with placeholders, returning the content.
fn extract_inline(text: &str, inlines: &mut Vec<String>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(close) = (i + 1..chars.len()).find(|&k| chars[k] == '`') {
                let body: String = chars[i + 1..close].iter().collect();
                let index = inlines.len();
                inlines.push(body);
                out.push_str(&format!("{IC}{index}\u{0}"));
                i = close + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn run_len(chars: &[char], start: usize, ch: char) -> usize {
    chars[start..].iter().take_while(|c| **c == ch).count()
}

/// `# Title` becomes a bold marker. Six levels collapse to one: Telegram has a
/// single weight, and a hierarchy of fake weights reads as broken.
fn headings(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&hashes) {
                let rest = trimmed[hashes..]
                    .strip_prefix(' ')
                    .unwrap_or(&trimmed[hashes..]);
                if !rest.is_empty() {
                    out.push(format!("{B_OPEN}{rest}{B_CLOSE}"));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    out.join("\n")
}

fn strip_blockquote(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let trimmed = line.trim_start();
            match trimmed.strip_prefix('>') {
                Some(rest) => rest.strip_prefix(' ').unwrap_or(rest).to_string(),
                None => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `[label](url)` into an anchor. Only http(s), so a `javascript:` or `file:`
/// URL cannot be made clickable.
fn links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == '[' {
            if let Some((label, url, next)) = take_link(&bytes, i) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    out.push_str(&format!("<a href=\"{url}\">{label}</a>"));
                } else {
                    // Not a safe scheme. Show it rather than link it.
                    out.push_str(&label);
                }
                i = next;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn take_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let close = (start + 1..chars.len()).find(|&k| chars[k] == ']')?;
    if close + 1 >= chars.len() || chars[close + 1] != '(' {
        return None;
    }
    let paren = (close + 2..chars.len()).find(|&k| chars[k] == ')')?;
    Some((
        chars[start + 1..close].iter().collect(),
        chars[close + 2..paren].iter().collect(),
        paren + 1,
    ))
}

/// `**text**` and `__text__`.
fn bold(text: &str) -> String {
    let mut out = text.to_string();
    for marker in ["**", "__"] {
        let mut result = String::with_capacity(out.len());
        let chars: Vec<char> = out.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if starts_with_run(&chars, i, marker) {
                let after = i + marker.chars().count();
                if let Some(end) = find_run(&chars, after, marker) {
                    let body: String = chars[after..end].iter().collect();
                    if !body.is_empty() {
                        result.push_str(&format!("<b>{body}</b>"));
                        i = end + marker.chars().count();
                        continue;
                    }
                }
            }
            result.push(chars[i]);
            i += 1;
        }
        out = result;
    }
    out
}

/// `_text_` only when not surrounded by word characters, so `some_var_name`
/// keeps its underscores instead of becoming italics.
fn italic(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '_' && run_len(&chars, i, '_') == 1 {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let boundary_ok = prev.is_none_or(|c| !c.is_alphanumeric());
            if boundary_ok {
                if let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == '_') {
                    let next = chars.get(end + 1).copied();
                    if next.is_none_or(|c| !c.is_alphanumeric()) && end > i + 1 {
                        let body: String = chars[i + 1..end].iter().collect();
                        out.push_str(&format!("<i>{body}</i>"));
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn strikethrough(text: &str) -> String {
    let mut out = text.to_string();
    for marker in ["~~", "__strike__"] {
        if marker == "__strike__" {
            continue;
        }
        let mut result = String::with_capacity(out.len());
        let chars: Vec<char> = out.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if starts_with_run(&chars, i, marker) {
                if let Some(end) = find_run(&chars, i + 2, marker) {
                    result.push_str(&format!(
                        "<s>{}</s>",
                        chars[i + 2..end].iter().collect::<String>()
                    ));
                    i = end + 2;
                    continue;
                }
            }
            result.push(chars[i]);
            i += 1;
        }
        out = result;
    }
    out
}

fn starts_with_run(chars: &[char], i: usize, marker: &str) -> bool {
    let m: Vec<char> = marker.chars().collect();
    chars.len() >= i + m.len() && chars[i..i + m.len()] == m[..]
}

/// Finds a closing run, skipping over an escaped one.
fn find_run(chars: &[char], from: usize, marker: &str) -> Option<usize> {
    let m: Vec<char> = marker.chars().collect();
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars.len() >= i + m.len() && chars[i..i + m.len()] == m[..] {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// `- item` becomes a bullet. Telegram has no list markup, so the marker has to
/// be literal text.
fn bullets(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("- ") {
            out.push(format!("• {rest}"));
        } else if let Some(rest) = trimmed.strip_prefix("* ") {
            out.push(format!("• {rest}"));
        } else {
            out.push(line.to_string());
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_becomes_a_tag_not_literal_asterisks() {
        assert_eq!(to_telegram_html("a **bold** word"), "a <b>bold</b> word");
        assert_eq!(to_telegram_html("__also bold__"), "<b>also bold</b>");
    }

    #[test]
    fn headings_become_bold_without_hashes() {
        assert_eq!(
            to_telegram_html("# How Force Works"),
            "<b>How Force Works</b>"
        );
        assert_eq!(to_telegram_html("### Step 1"), "<b>Step 1</b>");
    }

    #[test]
    fn the_tags_survive_escaping_because_they_are_added_after() {
        // The order that matters: escaping runs before these substitutions, so
        // the injected `<b>` is real markup rather than escaped text.
        let out = to_telegram_html("**x < y**");
        assert!(out.contains("<b>"), "{out}");
        assert!(out.contains("&lt;"), "{out}");
    }

    #[test]
    fn angle_brackets_from_the_model_are_escaped() {
        // Without this a model writing `<script>` sends real markup.
        assert_eq!(to_telegram_html("a < b"), "a &lt; b");
        assert_eq!(to_telegram_html("a & b"), "a &amp; b");
    }

    #[test]
    fn inline_code_keeps_its_content_literal() {
        assert_eq!(
            to_telegram_html("use `a < b` here"),
            "use <code>a &lt; b</code> here"
        );
    }

    #[test]
    fn code_inside_bold_is_not_double_escaped() {
        assert_eq!(to_telegram_html("**`x_y`**"), "<b><code>x_y</code></b>");
    }

    #[test]
    fn a_fenced_block_becomes_pre_code() {
        let out = to_telegram_html("before\n```rust\nlet x = a < b;\n```\nafter");
        assert!(out.contains("<pre><code>"), "{out}");
        assert!(out.contains("a &lt; b"), "code must be escaped: {out}");
        assert!(!out.contains("rust"), "info string should not leak: {out}");
    }

    #[test]
    fn a_variable_name_is_not_mistaken_for_italics() {
        assert_eq!(
            to_telegram_html("set some_var_name = 1"),
            "set some_var_name = 1"
        );
    }

    #[test]
    fn genuine_italics_are_converted() {
        assert_eq!(
            to_telegram_html("an _italic_ word"),
            "an <i>italic</i> word"
        );
    }

    #[test]
    fn strikethrough_is_converted() {
        assert_eq!(to_telegram_html("~~gone~~"), "<s>gone</s>");
    }

    #[test]
    fn links_become_anchors() {
        assert_eq!(
            to_telegram_html("see [docs](https://ex.com/a_b)"),
            "see <a href=\"https://ex.com/a_b\">docs</a>"
        );
    }

    #[test]
    fn an_unsafe_link_scheme_is_not_made_clickable() {
        // A model emitting `javascript:` must not produce a live link.
        let out = to_telegram_html("[click](javascript:alert(1))");
        assert!(!out.contains("<a href"), "{out}");
    }

    #[test]
    fn bullets_become_literal_markers() {
        assert_eq!(to_telegram_html("- one\n- two"), "• one\n• two");
    }

    #[test]
    fn blockquote_markers_are_dropped() {
        assert_eq!(to_telegram_html("> quoted"), "quoted");
    }

    #[test]
    fn an_unclosed_emphasis_marker_stays_literal() {
        // Losing the reply to a converter error would be worse than stray
        // asterisks.
        assert_eq!(to_telegram_html("2 * 3 = 6"), "2 * 3 = 6");
    }

    #[test]
    fn empty_input_produces_empty_output() {
        assert_eq!(to_telegram_html(""), "");
    }

    #[test]
    fn a_realistic_model_answer_converts_end_to_end() {
        // Shaped like the message that prompted this: headings, bold, italics,
        // bullets, a formula, and a table row.
        let text = "# Calculation Example\n\n\
                    A **1,500 kg** car accelerates from rest to **20 m/s**.\n\n\
                    ### Step 1\n\
                    - Mass (m) = 1,500 kg\n\
                    - Force (F) = ?\n\n\
                    $$F = m \\times a$$\n\n\
                    **Answer:** 3,000 Newtons.\n";
        let out = to_telegram_html(text);
        assert!(!out.contains("**"), "bold residue: {out}");
        assert!(!out.contains("###"), "heading residue: {out}");
        assert!(out.contains("<b>"), "{out}");
        assert!(out.contains("• "), "{out}");
        // No raw angle brackets may survive outside generated tags.
        let stripped = out
            .replace("<b>", "")
            .replace("</b>", "")
            .replace("<i>", "")
            .replace("</i>", "")
            .replace("<s>", "")
            .replace("</s>", "")
            .replace("<code>", "")
            .replace("</code>", "")
            .replace("<pre>", "")
            .replace("</pre>", "")
            .replace("<a href=\"", "")
            .replace("\">", "")
            .replace("</a>", "");
        assert!(!stripped.contains('<'), "unescaped < in: {stripped}");
        assert!(!stripped.contains('>'), "unescaped > in: {stripped}");
    }
}
