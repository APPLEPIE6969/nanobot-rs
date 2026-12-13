//! HTML to text.
//!
//! A focused extractor rather than a full HTML parser. The goal is a readable
//! page for the model, not a faithful DOM, and a full parser is a dependency
//! with a parse cost that the low-memory budget does not need.
//!
//! What it does handle, because real pages need it: script and style bodies
//! (whose contents are code, not prose), comments, block-level tags (which
//! become line breaks), and HTML entities (which are otherwise shown to the
//! model as `&`).

/// Converts an HTML document into readable plain text.
///
/// Block-level tags become newlines, everything else is stripped, and entities
/// are decoded. Whitespace is collapsed so the model does not spend its
/// context on layout.
pub fn to_text(html: &str) -> String {
    let stripped = remove_bodies(html, "script");
    let stripped = remove_bodies(&stripped, "style");
    let stripped = remove_comments(&stripped);
    let stripped = remove_bodies(&stripped, "noscript");
    let with_breaks = insert_breaks(&stripped);
    let without_tags = strip_tags(&with_breaks);
    let decoded = decode_entities(&without_tags);
    normalize_whitespace(&decoded)
}

/// Removes an element and everything inside it.
///
/// `<script>` and `<style>` matter: their contents are JavaScript and CSS, and
/// a page with a large inline script would otherwise hand the model a wall of
/// code in place of the article.
fn remove_bodies(html: &str, tag: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut cursor = 0usize;
    while let Some(start) = lower[cursor..].find(&open) {
        let start = cursor + start;
        // The opening tag must end here; `<scriptish` is not a script tag.
        let after = &lower[start + open.len()..];
        let is_tag = after
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(false);
        if !is_tag {
            out.push_str(&html[cursor..start + open.len()]);
            cursor = start + open.len();
            continue;
        }
        out.push_str(&html[cursor..start]);
        match lower[start..].find(&close) {
            Some(offset) => {
                let end = start + offset;
                // Skip past the closing tag itself.
                match lower[end..].find('>') {
                    Some(tag_end) => cursor = end + tag_end + 1,
                    None => cursor = html.len(),
                }
            }
            None => {
                // Unclosed: drop the rest rather than emitting the body.
                cursor = html.len();
            }
        }
    }
    out.push_str(&html[cursor.min(html.len())..]);
    out
}

/// Removes HTML comments.
fn remove_comments(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    while let Some(start) = html[cursor..].find("<!--") {
        out.push_str(&html[cursor..start]);
        match html[start + 4..].find("-->") {
            Some(offset) => cursor = start + 4 + offset + 3,
            None => {
                cursor = html.len();
            }
        }
    }
    out.push_str(&html[cursor.min(html.len())..]);
    out
}

/// The tags that imply a line break.
const BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "ul",
    "ol",
    "tr",
    "table",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "nav",
    "aside",
    "blockquote",
    "pre",
    "hr",
    "figure",
    "figcaption",
    "dd",
    "dt",
    "main",
    "form",
    "td",
    "th",
    "tr",
    "option",
    "label",
];

/// Replaces block-level tags with newlines.
///
/// Inline tags are removed without leaving a space behind. A space there
/// would corrupt the prose: `<b>snippet</b>.` would come out as
/// `snippet .`, and the model reads that as a typo in the source rather than
/// as markup.
fn insert_breaks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while cursor < html.len() {
        let Some(rel) = lower[cursor..].find('<') else {
            out.push_str(&html[cursor..]);
            break;
        };
        let start = cursor + rel;
        out.push_str(&html[cursor..start]);
        let Some(tag_end) = html[start..].find('>') else {
            out.push_str(&html[start..]);
            break;
        };
        let tag = &html[start + 1..start + tag_end];
        let name = tag_name(tag);
        if BLOCK_TAGS.contains(&name.as_str()) {
            out.push('\n');
        }
        cursor = start + tag_end + 1;
    }
    out
}

/// Removes every tag.
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut inside_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            other if !inside_tag => out.push(other),
            _ => {}
        }
    }
    out
}

/// The name of a tag, lowercased.
fn tag_name(tag: &str) -> String {
    let trimmed = tag.trim_start_matches('/').trim_start();
    let end = trimmed
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .unwrap_or(trimmed.len());
    trimmed[..end].to_ascii_lowercase()
}

/// Decodes the HTML entities that appear in prose.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(semi) = tail[..tail.len().min(12)].find(';') else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        match decode_one(entity) {
            Some(decoded) => {
                out.push_str(&decoded);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decodes one entity body, without the `&` or `;`.
fn decode_one(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "quot" => return Some("\"".to_string()),
        "apos" => return Some("'".to_string()),
        "nbsp" => return Some(" ".to_string()),
        "hellip" => return Some("\u{2026}".to_string()),
        "mdash" => return Some("\u{2014}".to_string()),
        "ndash" => return Some("\u{2013}".to_string()),
        "rsquo" => return Some("\u{2019}".to_string()),
        "lsquo" => return Some("\u{2018}".to_string()),
        "ldquo" => return Some("\u{201c}".to_string()),
        "rdquo" => return Some("\u{201d}".to_string()),
        _ => {}
    }
    if let Some(digits) = entity.strip_prefix('#') {
        let code = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            digits.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    None
}

/// Collapses runs of spaces and blank lines.
fn normalize_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_lines = 0usize;
    for line in text.lines() {
        let collapsed = collapse_spaces(line);
        if collapsed.trim().is_empty() {
            blank_lines += 1;
            if blank_lines <= 1 {
                out.push('\n');
            }
            continue;
        }
        blank_lines = 0;
        out.push_str(collapsed.trim_end());
        out.push('\n');
    }
    out.trim().to_string()
}

/// Collapses runs of spaces and tabs within a line.
fn collapse_spaces(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_space = false;
    for ch in line.chars() {
        if ch == ' ' || ch == '\t' {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{decode_entities, normalize_whitespace, strip_tags, to_text};

    #[test]
    fn plain_text_survives_unchanged() {
        assert_eq!(to_text("Hello there"), "Hello there");
    }

    #[test]
    fn script_bodies_are_removed() {
        let html = "<html><script>var x = 1; alert('hi');</script><p>Body</p></html>";
        let text = to_text(html);
        assert!(!text.contains("alert"), "{text}");
        assert!(text.contains("Body"), "{text}");
    }

    #[test]
    fn style_bodies_are_removed() {
        let html = "<style>body { color: red; }</style><p>Body</p>";
        let text = to_text(html);
        assert!(!text.contains("color"), "{text}");
        assert!(text.contains("Body"), "{text}");
    }

    #[test]
    fn comments_are_removed() {
        let html = "<p>Before<!-- hidden -->After</p>";
        let text = to_text(html);
        assert!(!text.contains("hidden"), "{text}");
        assert!(text.contains("Before"), "{text}");
        assert!(text.contains("After"), "{text}");
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(decode_entities("a & b"), "a & b");
        assert_eq!(decode_entities("<tag>"), "<tag>");
        assert_eq!(decode_entities("\"quoted\""), "\"quoted\"");
        assert_eq!(decode_entities("&#65;"), "A");
        assert_eq!(decode_entities("&#x41;"), "A");
        // An unknown entity is left alone rather than mangled.
        assert_eq!(decode_entities("&unknown;"), "&unknown;");
    }

    #[test]
    fn block_tags_become_line_breaks() {
        let html = "<p>One</p><p>Two</p><li>Three</li>";
        let text = to_text(html);
        assert!(text.contains("One"), "{text}");
        assert!(text.contains("Two"), "{text}");
        assert!(text.contains("Three"), "{text}");
        // A paragraph boundary is a line break, not a run-on.
        assert!(!text.contains("OneTwo"), "{text}");
    }

    #[test]
    fn an_inline_tag_does_not_leave_a_space_behind() {
        // `<b>snippet</b>.` must come out as `snippet.` and not `snippet .`.
        // The model reads the second as a typo in the source rather than as
        // markup.
        let text = to_text("<p>The first <b>snippet</b>.</p>");
        assert_eq!(text, "The first snippet.");
    }

    #[test]
    fn tags_are_stripped() {
        assert_eq!(strip_tags("<b>bold</b>"), "bold");
    }

    #[test]
    fn runs_of_blank_lines_collapse() {
        let text = normalize_whitespace("a\n\n\n\n\nb");
        assert_eq!(text, "a\n\nb");
    }

    #[test]
    fn a_long_document_is_reduced_to_its_prose() {
        let html = "<html><head><title>T</title><style>a{}</style></head><body>\
                    <h1>Heading</h1><p>First paragraph with <a href=\"http://x\">a link</a>.</p>\
                    <p>Second paragraph.</p></body></html>";
        let text = to_text(html);
        assert!(text.contains("Heading"), "{text}");
        assert!(text.contains("First paragraph"), "{text}");
        assert!(text.contains("a link"), "{text}");
        assert!(text.contains("Second paragraph"), "{text}");
        assert!(!text.contains("a{}"), "{text}");
    }
}
