//! Small shared helpers: bounded text, query tokenization, globs and HTML.

use sha2::{Digest, Sha256};
use std::path::Path;

pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

pub fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub const STOPWORDS: &[&str] = &[
    "the", "and", "for", "are", "but", "not", "you", "all", "can", "had", "her", "was", "one",
    "our", "out", "has", "his", "how", "its", "may", "new", "now", "old", "see", "way", "who",
    "did", "get", "got", "let", "say", "she", "too", "use", "will", "with", "this", "that", "from",
    "they", "been", "have", "many", "some", "them", "than", "each", "make", "like", "just", "over",
    "such", "take", "into", "year", "your", "good", "could", "would", "about", "which", "their",
    "there", "other", "after", "should", "through", "also", "more", "most", "only", "very", "when",
    "what", "then", "these", "those", "being", "does", "done", "both", "same", "still", "while",
    "where", "here", "were", "much", "update", "updates", "updated", "deps", "dev", "tests",
    "test", "add", "added", "fix", "fixed", "run", "running", "using",
];

/// Extract lowercase alphanumeric-ish tokens from a user query, dropping FTS
/// operators and punctuation, then stopwords (falling back to all tokens).
pub fn query_tokens(query: &str) -> Vec<String> {
    let mut deduped: Vec<String> = Vec::new();
    for raw in query.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"' | '(' | ')' | '{' | '}' | '[' | ']' | '*' | ':' | '^' | '~' | '\\'
            )
    }) {
        let token = raw.trim().to_ascii_lowercase();
        if token.is_empty()
            || matches!(token.as_str(), "and" | "or" | "not" | "near")
            || deduped.contains(&token)
        {
            continue;
        }
        deduped.push(token);
    }
    let meaningful: Vec<String> = deduped
        .iter()
        .filter(|token| !STOPWORDS.contains(&token.as_str()))
        .cloned()
        .collect();
    if meaningful.is_empty() {
        deduped
    } else {
        meaningful
    }
}

/// Build a safe FTS5 MATCH expression from tokens.
pub fn fts_query(tokens: &[String], all: bool) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    let joiner = if all { " " } else { " OR " };
    tokens
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "")))
        .collect::<Vec<_>>()
        .join(joiner)
}

/// Snippet centered on the first matching token, bounded by `max_chars`.
pub fn extract_snippet(content: &str, tokens: &[String], max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let lower = content.to_lowercase();
    let mut positions: Vec<usize> = Vec::new();
    for token in tokens {
        if token.is_empty() {
            continue;
        }
        let mut start = 0;
        while let Some(index) = lower[start..].find(token) {
            let absolute = start + index;
            positions.push(absolute);
            start = absolute + token.len();
            if positions.len() >= 8 {
                break;
            }
        }
        if positions.len() >= 8 {
            break;
        }
    }
    if positions.is_empty() {
        return format!("{}…", truncate_chars(content, max_chars));
    }
    positions.sort_unstable();
    let center = positions[0];
    let window = max_chars.saturating_sub(2) / 2;
    let mut start_byte = center.saturating_sub(window);
    while start_byte > 0 && !content.is_char_boundary(start_byte) {
        start_byte -= 1;
    }
    let mut end_byte = (center + window).min(content.len());
    while end_byte < content.len() && !content.is_char_boundary(end_byte) {
        end_byte += 1;
    }
    let mut out = String::new();
    if start_byte > 0 {
        out.push('…');
    }
    out.push_str(&content[start_byte..end_byte]);
    if end_byte < content.len() {
        out.push('…');
    }
    out
}

/// Simple glob matcher supporting `*`, `**`, `?` against POSIX-style paths.
pub fn glob_match(pattern: &str, value: &str) -> bool {
    fn inner(p: &[u8], v: &[u8]) -> bool {
        if p.is_empty() {
            return v.is_empty();
        }
        if p.len() >= 2 && p[0] == b'*' && p[1] == b'*' {
            if p.len() >= 3 && p[2] == b'/' {
                let rest = &p[3..];
                if inner(rest, v) {
                    return true;
                }
                for i in 0..v.len() {
                    if v[i] == b'/' && inner(rest, &v[i + 1..]) {
                        return true;
                    }
                }
                return false;
            }
            let rest = &p[2..];
            for i in 0..=v.len() {
                if inner(rest, &v[i..]) {
                    return true;
                }
            }
            return false;
        }
        match p[0] {
            b'*' => {
                let rest = &p[1..];
                for i in 0..=v.len() {
                    if i > 0 && v[i - 1] == b'/' {
                        break;
                    }
                    if inner(rest, &v[i..]) {
                        return true;
                    }
                }
                false
            }
            b'?' => !v.is_empty() && v[0] != b'/' && inner(&p[1..], &v[1..]),
            byte => !v.is_empty() && v[0] == byte && inner(&p[1..], &v[1..]),
        }
    }
    inner(pattern.as_bytes(), value.as_bytes())
}

pub fn matches_any(rel_posix: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let basename = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    for pattern in patterns {
        if !pattern.contains('/') && !pattern.contains('*') && !pattern.contains('?') {
            if basename == pattern || rel_posix.split('/').any(|segment| segment == pattern) {
                return true;
            }
            continue;
        }
        if glob_match(pattern, rel_posix) || glob_match(pattern, basename) {
            return true;
        }
    }
    false
}

pub fn path_contains_root(root: &Path, candidate: &Path) -> bool {
    let root_text = root.to_string_lossy();
    let candidate_text = candidate.to_string_lossy();
    #[cfg(windows)]
    {
        let root = root_text.to_ascii_lowercase();
        let candidate = candidate_text.to_ascii_lowercase();
        return candidate == root
            || candidate.starts_with(&format!("{}\\", root.trim_end_matches('\\')));
    }
    #[cfg(not(windows))]
    {
        candidate_text == root_text
            || candidate_text.starts_with(&format!("{}/", root_text.trim_end_matches('/')))
    }
}

/// Decode common HTML entities.
fn decode_entities(input: &str) -> String {
    let mut out = input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    // Numeric entities (bounded scan).
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(index) = rest.find("&#") {
        result.push_str(&rest[..index]);
        let tail = &rest[index + 2..];
        let (digits, after) = match tail.find(';') {
            Some(end) => (&tail[..end], &tail[end + 1..]),
            None => break,
        };
        let decoded = if let Some(hex) = digits
            .strip_prefix('x')
            .or_else(|| digits.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
        } else {
            digits.parse::<u32>().ok().and_then(char::from_u32)
        };
        if let Some(ch) = decoded {
            result.push(ch);
        }
        rest = after;
    }
    result.push_str(rest);
    out = result;
    out
}

/// Cheap HTML → text conversion: drops script/style/nav/header/footer blocks,
/// turns headings into markdown `#` lines, and keeps code blocks fenced-ish.
pub fn html_to_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut index = 0usize;
    let lower = html.to_ascii_lowercase();
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let Some(rel_end) = lower[index..].find('>') else {
                break;
            };
            let end = index + rel_end;
            let tag = lower[index + 1..end].trim_start();
            let closing = tag.starts_with('/');
            let name: String = tag
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if !closing
                && matches!(
                    name.as_str(),
                    "script" | "style" | "noscript" | "svg" | "nav" | "footer"
                )
            {
                let close = format!("</{name}");
                if let Some(close_rel) = lower[end..].find(&close) {
                    if let Some(close_end_rel) = lower[end + close_rel..].find('>') {
                        index = end + close_rel + close_end_rel + 1;
                        continue;
                    }
                }
                break;
            }
            match name.as_str() {
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if !closing => {
                    let level = name[1..].parse::<usize>().unwrap_or(1);
                    if !text.ends_with('\n') && !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&"#".repeat(level));
                    text.push(' ');
                }
                "li" if !closing => {
                    if !text.ends_with('\n') && !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("- ");
                }
                "p" | "div" | "section" | "article" | "li" | "tr" | "br" => {
                    if (closing || name == "br") && !text.ends_with('\n') {
                        text.push('\n');
                    }
                }
                "pre" if closing => {
                    text.push_str("\n```\n");
                }
                "pre" => {
                    if !text.ends_with('\n') && !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("```\n");
                }
                _ => {}
            }
            index = end + 1;
        } else {
            let next = lower[index..]
                .find('<')
                .map(|rel| index + rel)
                .unwrap_or(bytes.len());
            let chunk = &html[index..next];
            let collapsed = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
            if !collapsed.is_empty() {
                if !text.ends_with('\n') && !text.is_empty() && !text.ends_with(' ') {
                    text.push(' ');
                }
                text.push_str(&decode_entities(&collapsed));
            }
            index = next;
        }
    }
    normalize_blank_lines(&text)
}

pub fn normalize_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blank += 1;
            if blank > 2 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_tokens_drop_stopwords_and_duplicates() {
        assert_eq!(
            query_tokens("The Error error handling FROM parser"),
            vec!["error", "handling", "parser"]
        );
        assert_eq!(query_tokens("the and"), vec!["the"]);
    }

    #[test]
    fn globs_match_segments() {
        assert!(!glob_match("*.rs", "src/lib.rs"));
        assert!(glob_match("**/*.rs", "src/lib.rs"));
        assert!(glob_match("**/*.md", "README.md"));
        assert!(glob_match("**/*.md", "docs/guide.md"));
        assert!(glob_match("*.rs", "lib.rs"));
        assert!(matches_any("src/lib.rs", &["src/*.rs".into()]));
        assert!(matches_any("docs/readme.md", &["readme.md".into()]));
    }

    #[test]
    fn html_conversion_strips_scripts_and_keeps_headings() {
        let html = "<html><head><style>x{}</style></head><body><h1>Title</h1><p>Hello &amp; world</p><script>evil()</script></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("# Title"));
        assert!(text.contains("Hello & world"));
        assert!(!text.contains("evil"));
        assert!(!text.contains("<h1>"));
    }

    #[test]
    fn snippet_focuses_on_match() {
        let content = format!("{}needle{}", "a".repeat(2000), "b".repeat(2000));
        let snippet = extract_snippet(&content, &["needle".into()], 200);
        assert!(snippet.contains("needle"));
        assert!(snippet.starts_with('…'));
    }
}
