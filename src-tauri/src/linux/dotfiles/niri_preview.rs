use std::{borrow::Cow, ops::Range};

use kdl::KdlDocument;

use crate::repositories::services::env::is_denied_env_name;

const HIDDEN: &str =
    "// Preview hidden because the Niri configuration could not be safely parsed.\n";
const MAX_KDL_DEPTH: usize = 32;

pub(super) fn mask_credentials(text: &str) -> (Cow<'_, str>, bool) {
    match credential_ranges(text) {
        Some(ranges) if ranges.is_empty() => (Cow::Borrowed(text), false),
        Some(ranges) => {
            let mut output = String::new();
            let mut from = 0;
            for range in ranges {
                output.push_str(&text[from..range.start]);
                output.push_str("\"[REDACTED]\"");
                from = range.end;
            }
            output.push_str(&text[from..]);
            (Cow::Owned(output), true)
        }
        None => (Cow::Borrowed(HIDDEN), true),
    }
}

fn credential_ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let document: KdlDocument = parse_projection(text)?.parse().ok()?;
    let mut pending = vec![&document];
    let mut ranges = Vec::new();
    while let Some(document) = pending.pop() {
        for node in document.nodes() {
            if is_denied_env_name(node.name().value()) {
                ranges.extend(node.entries().iter().map(|entry| {
                    let span = entry.span();
                    span.offset()..span.offset() + span.len()
                }));
            }
            pending.extend(node.children());
        }
    }
    ranges.sort_unstable_by_key(|range| range.start);
    let mut previous_end = 0;
    for range in &ranges {
        if range.start < previous_end || range.is_empty() || text.get(range.clone()).is_none() {
            return None;
        }
        previous_end = range.end;
    }
    Some(ranges)
}

fn parse_projection(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut projection = bytes.to_vec();
    let mut at = 0;
    let mut depth = 0_usize;
    while at < bytes.len() {
        match &bytes[at..] {
            [b'/', b'/', ..] => {
                at += text[at..]
                    .find(['\r', '\n', '\u{0085}', '\u{000c}', '\u{2028}', '\u{2029}'])
                    .unwrap_or(bytes.len() - at);
            }
            [b'/', b'*', ..] => {
                // Blank nested comments without sending their recursive grammar to the parser.
                let end = block_comment_end(bytes, at + 2)?;
                projection[at..end].fill(b' ');
                at = end;
            }
            [b'/', b'-', ..] => {
                // Disabled nodes and arguments are still visible in the original text.
                projection[at..at + 2].fill(b' ');
                at += 2;
            }
            [b'"', ..] => at = quoted_end(bytes, at + 1)?,
            [b'{', ..] => {
                depth += 1;
                if depth > MAX_KDL_DEPTH {
                    return None;
                }
                at += 1;
            }
            [b'}', ..] => {
                depth = depth.checked_sub(1)?;
                at += 1;
            }
            [b'r', rest @ ..] => {
                let hashes = rest.iter().take_while(|&&byte| byte == b'#').count();
                if rest.get(hashes) == Some(&b'"') {
                    let closing = &text[at + 1..at + 1 + hashes];
                    let body = at + 2 + hashes;
                    let quote = text[body..]
                        .match_indices('"')
                        .find(|(index, _)| text[body + index + 1..].starts_with(closing))?
                        .0;
                    at = body + quote + 1 + hashes;
                } else {
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
    String::from_utf8(projection).ok()
}

fn quoted_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'"' => return Some(at + 1),
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
    None
}

fn block_comment_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    let mut depth = 1;
    while at < bytes.len() {
        match &bytes[at..] {
            [b'/', b'*', ..] => {
                depth += 1;
                at += 2;
            }
            [b'*', b'/', ..] => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += 1,
        }
    }
    None
}
